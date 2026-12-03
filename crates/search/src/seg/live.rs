//! The live bitmap and the delete delta (`T037`;
//! `contracts/segment-format-v1.md` §5.8; `contracts/persistence-v1.md` §4).
//!
//! `LIVE` is one serialized `roaring` bitmap written at segment creation; a
//! deletion since then is a `.del` delta and effective liveness is
//! `base AND NOT delta`. The bitmap is the format: a set bit is a live doc.
//! A base bitmap naming a doc outside `0..max_doc` is
//! [`SegmentError::LiveShape`]; a delta that fails to parse is refused rather
//! than served as "no deletes".

use roaring::RoaringBitmap;

use crate::seg::error::SegmentError;

/// The base live set of one segment.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct LiveDocs {
    pub bitmap: RoaringBitmap,
}

impl LiveDocs {
    /// Every doc `0..max_doc` is live.
    pub fn all_live(max_doc: u32) -> Self {
        Self {
            bitmap: (0..max_doc).collect(),
        }
    }

    /// Build from explicit doc ids (ids at or above `max_doc` are refused).
    pub fn from_docs(docs: impl IntoIterator<Item = u32>, max_doc: u32) -> Result<Self, SegmentError> {
        let mut bitmap = RoaringBitmap::new();
        for doc in docs {
            if doc >= max_doc {
                return Err(SegmentError::LiveShape {
                    max_doc,
                    breach: doc,
                });
            }
            bitmap.insert(doc);
        }
        Ok(Self { bitmap })
    }

    pub fn is_live(&self, doc: u32) -> bool {
        self.bitmap.contains(doc)
    }

    pub fn len(&self) -> u64 {
        self.bitmap.len()
    }

    pub fn is_empty(&self) -> bool {
        self.bitmap.is_empty()
    }

    /// Docs in ascending order.
    pub fn iter(&self) -> impl Iterator<Item = u32> + '_ {
        self.bitmap.iter()
    }

    /// Serialize (`RoaringBitmap::serialize_into`).
    pub fn encode(&self) -> Result<Vec<u8>, SegmentError> {
        let mut out = Vec::new();
        self.bitmap
            .serialize_into(&mut out)
            .map_err(|error| SegmentError::corrupt("LIVE", format!("roaring encode: {error}")))?;
        Ok(out)
    }

    /// Deserialize and validate against `max_doc` ([`SegmentError::LiveShape`]).
    pub fn decode(bytes: &[u8], max_doc: u32) -> Result<Self, SegmentError> {
        let bitmap = RoaringBitmap::deserialize_from(bytes).map_err(|error| {
            SegmentError::corrupt("LIVE", format!("roaring decode: {error}"))
        })?;
        if let Some(breach) = bitmap.iter().find(|doc| *doc >= max_doc) {
            return Err(SegmentError::LiveShape { max_doc, breach });
        }
        Ok(Self { bitmap })
    }
}

/// The delete delta of one segment (`deletes/<segment-uuid>.del`).
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct DeleteDelta {
    pub bitmap: RoaringBitmap,
}

impl DeleteDelta {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn from_docs(docs: impl IntoIterator<Item = u32>) -> Self {
        Self {
            bitmap: docs.into_iter().collect(),
        }
    }

    pub fn insert(&mut self, doc: u32) {
        self.bitmap.insert(doc);
    }

    pub fn is_deleted(&self, doc: u32) -> bool {
        self.bitmap.contains(doc)
    }

    pub fn len(&self) -> u64 {
        self.bitmap.len()
    }

    pub fn is_empty(&self) -> bool {
        self.bitmap.is_empty()
    }

    /// `base AND NOT delta` (§5.8, §4).
    pub fn effective_live(&self, base: &LiveDocs) -> RoaringBitmap {
        &base.bitmap - &self.bitmap
    }

    pub fn is_live(&self, base: &LiveDocs, doc: u32) -> bool {
        base.is_live(doc) && !self.is_deleted(doc)
    }

    pub fn encode(&self) -> Result<Vec<u8>, SegmentError> {
        let mut out = Vec::new();
        self.bitmap
            .serialize_into(&mut out)
            .map_err(|error| SegmentError::corrupt("LIVE", format!("roaring encode: {error}")))?;
        Ok(out)
    }

    pub fn decode(bytes: &[u8]) -> Result<Self, SegmentError> {
        let bitmap = RoaringBitmap::deserialize_from(bytes).map_err(|error| {
            SegmentError::corrupt(
                "DELETES",
                format!("delete_delta_corrupt: {error}"),
            )
        })?;
        Ok(Self { bitmap })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_base_bitmap_roundtrips_and_respects_max_doc() {
        let live = LiveDocs::all_live(5);
        assert_eq!(live.len(), 5);
        assert!(live.is_live(4));
        assert!(!live.is_live(5));
        let bytes = live.encode().unwrap();
        assert_eq!(LiveDocs::decode(&bytes, 5).unwrap(), live);

        // A bitmap naming a doc past max_doc is a live-shape refusal.
        match LiveDocs::decode(&bytes, 3).unwrap_err() {
            SegmentError::LiveShape { max_doc, breach } => {
                assert_eq!(max_doc, 3);
                assert!(breach >= 3);
            }
            other => panic!("expected LiveShape, got {other:?}"),
        }
        assert!(LiveDocs::from_docs([0, 9], 4).is_err());
    }

    #[test]
    fn effective_liveness_is_base_and_not_delta() {
        let base = LiveDocs::from_docs([0, 1, 2, 3, 4], 5).unwrap();
        let delta = DeleteDelta::from_docs([1, 3]);
        assert!(delta.is_live(&base, 0));
        assert!(!delta.is_live(&base, 1));
        assert!(delta.is_live(&base, 2));
        assert!(!delta.is_live(&base, 3));
        let live = delta.effective_live(&base);
        assert_eq!(live.iter().collect::<Vec<u32>>(), vec![0, 2, 4]);

        let other = LiveDocs::from_docs([0, 2], 5).unwrap();
        assert!(!delta.is_live(&other, 1), "a doc dead in the base is dead");
    }

    #[test]
    fn the_delta_roundtrips_and_a_corrupt_delta_is_refused() {
        let delta = DeleteDelta::from_docs([2, 7, 9]);
        let bytes = delta.encode().unwrap();
        assert_eq!(DeleteDelta::decode(&bytes).unwrap(), delta);
        let error = DeleteDelta::decode(&bytes[..3]).unwrap_err();
        assert!(error.to_string().contains("delete_delta_corrupt"), "{error}");
    }

    #[test]
    fn an_empty_delta_changes_nothing() {
        let base = LiveDocs::all_live(3);
        let delta = DeleteDelta::new();
        assert!(delta.is_empty());
        assert_eq!(delta.effective_live(&base), base.bitmap);
        assert_eq!(DeleteDelta::decode(&delta.encode().unwrap()).unwrap(), delta);
    }
}
