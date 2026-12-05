//! Sparse primary-key index (`contracts/part-format.md` §7).
//!
//! The index holds one entry per granule: the first row's key tuple and the
//! absolute offset of that granule's column-0 `SSB1` header. Keys are compared
//! bytewise because the key encoding is order-preserving.
//!
//! Two lookups exist on purpose:
//!
//! - [`SparseIndex::lookup`] is the contract's literal `partition_point(|e| e.key
//!   <= target) - 1`: the last entry not greater than the target.
//! - [`SparseIndex::scan_start`] is the granule a *range scan* must begin at. It
//!   uses a strict `<` lower bound and steps back one, so two granule-boundary
//!   rows with the same key are never skipped. The executor always uses this
//!   one; using `lookup` for a scan of a duplicated key would drop the earlier
//!   granule's matching rows.

use crate::error::ColumnarError;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SparseEntry {
    pub key: Vec<u8>,
    pub data_offset: u64,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct SparseIndex {
    entries: Vec<SparseEntry>,
}

impl SparseIndex {
    pub fn new(entries: Vec<SparseEntry>) -> Result<Self, ColumnarError> {
        for pair in entries.windows(2) {
            if pair[0].data_offset >= pair[1].data_offset {
                return Err(ColumnarError::Format {
                    what: "sparse_key_index".into(),
                    detail: format!(
                        "data_offset not strictly increasing: {} then {}",
                        pair[0].data_offset, pair[1].data_offset
                    ),
                });
            }
            if pair[0].key > pair[1].key {
                return Err(ColumnarError::Format {
                    what: "sparse_key_index".into(),
                    detail: "keys are not sorted".into(),
                });
            }
        }
        Ok(Self { entries })
    }

    pub fn entries(&self) -> &[SparseEntry] {
        &self.entries
    }

    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }

    pub fn len(&self) -> usize {
        self.entries.len()
    }

    /// The contract lookup: index of the last entry with `key <= target`.
    /// `None` when the target is below the first key.
    pub fn lookup(&self, target: &[u8]) -> Option<usize> {
        let count = self
            .entries
            .partition_point(|entry| entry.key.as_slice() <= target);
        count.checked_sub(1)
    }

    /// The first granule a scan of `target` must read. Never skips a granule
    /// whose key equals the target (duplicates may span granules).
    pub fn scan_start(&self, target: &[u8]) -> usize {
        self.entries
            .partition_point(|entry| entry.key.as_slice() < target)
            .saturating_sub(1)
    }

    /// The first granule whose key is greater than `target`, i.e. one past the
    /// last candidate for an upper bound. `len()` when all keys are `<=`.
    pub fn scan_end_exclusive(&self, target: &[u8]) -> usize {
        self.entries
            .partition_point(|entry| entry.key.as_slice() <= target)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn index() -> SparseIndex {
        SparseIndex::new(vec![
            SparseEntry { key: b"aa".to_vec(), data_offset: 100 },
            SparseEntry { key: b"bb".to_vec(), data_offset: 200 },
            // Duplicate key across two granules (allowed by the contract).
            SparseEntry { key: b"cc".to_vec(), data_offset: 300 },
            SparseEntry { key: b"cc".to_vec(), data_offset: 400 },
            SparseEntry { key: b"dd".to_vec(), data_offset: 500 },
        ])
        .unwrap()
    }

    /// T050: exact, low, high, missing and duplicate lookups.
    #[test]
    fn sparse_index_lookup_exact_low_high_missing_and_duplicate() {
        let index = index();
        assert_eq!(index.lookup(b"aa"), Some(0));
        // Below the first key: nothing to step into.
        assert_eq!(index.lookup(b"00"), None);
        // Missing between two keys: the previous entry.
        assert_eq!(index.lookup(b"bc"), Some(1));
        // Above the last key: the last entry.
        assert_eq!(index.lookup(b"zz"), Some(4));
        // Duplicate key: the last entry `<=` target.
        assert_eq!(index.lookup(b"cc"), Some(3));

        // A scan of the duplicated key starts at the granule *before* the first
        // equal key, so both equal-key granules are read.
        assert_eq!(index.scan_start(b"cc"), 1);
        assert_eq!(index.scan_end_exclusive(b"cc"), 4);
        assert_eq!(index.scan_start(b"00"), 0);
        assert_eq!(index.scan_start(b"zz"), 4);
    }

    /// T050: entry offsets are strictly increasing.
    #[test]
    fn key_index_is_strictly_increasing_in_data_offset() {
        let error = SparseIndex::new(vec![
            SparseEntry { key: b"a".to_vec(), data_offset: 100 },
            SparseEntry { key: b"b".to_vec(), data_offset: 100 },
        ])
        .unwrap_err();
        assert!(matches!(error, ColumnarError::Format { .. }));
        assert!(index().entries().windows(2).all(|w| w[0].data_offset < w[1].data_offset));
    }
}
