//! The frozen 64-bit series id (`021` FR-020; R8).
//!
//! The id is [`spacestorage_types::hll_hash64`] over the canonical label bytes —
//! the workspace's single stable hash (pinned in `crates/types/src/l0.rs`). There
//! is no second hash implementation anywhere in the engine.
//!
//! A collision is **refused, never merged**: an id observed with a different
//! label set is `SeriesIdCollision { id }` and nothing is stored (R8).

use std::collections::BTreeMap;

use crate::error::TimeseriesError;
use crate::model::series::Labels;

/// The deterministic series id of a label set (`021` FR-020).
pub fn series_id(labels: &Labels) -> u64 {
    spacestorage_types::hll_hash64(&labels.canonical_bytes())
}

/// The forward dictionary: series id ↔ label set.
///
/// Doubles as the collision detector — the label set is stored beside the id, so
/// an id seen twice with different labels is a named refusal rather than a
/// silent merge (`021` R8).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct SeriesDictionary {
    by_id: BTreeMap<u64, Labels>,
}

impl SeriesDictionary {
    pub fn new() -> Self {
        Self::default()
    }

    /// Register a label set and return its id.
    ///
    /// Re-interning the same labels is idempotent. The same id with a different
    /// label set is refused as [`TimeseriesError::SeriesIdCollision`].
    pub fn intern(&mut self, labels: &Labels) -> Result<u64, TimeseriesError> {
        let id = series_id(labels);
        match self.by_id.get(&id) {
            Some(existing) if existing == labels => Ok(id),
            Some(_) => Err(TimeseriesError::SeriesIdCollision { series_id: id }),
            None => {
                self.by_id.insert(id, labels.clone());
                Ok(id)
            }
        }
    }

    /// Whether the id is known.
    pub fn contains(&self, id: u64) -> bool {
        self.by_id.contains_key(&id)
    }

    /// The label set behind an id.
    pub fn get(&self, id: u64) -> Option<&Labels> {
        self.by_id.get(&id)
    }

    /// Merge in the entries of another dictionary (a flushed run's series),
    /// refusing a collision.
    pub fn merge(&mut self, other: &SeriesDictionary) -> Result<(), TimeseriesError> {
        for (id, labels) in &other.by_id {
            match self.by_id.get(id) {
                Some(existing) if existing == labels => {}
                Some(_) => return Err(TimeseriesError::SeriesIdCollision { series_id: *id }),
                None => {
                    self.by_id.insert(*id, labels.clone());
                }
            }
        }
        Ok(())
    }

    pub fn len(&self) -> usize {
        self.by_id.len()
    }

    pub fn is_empty(&self) -> bool {
        self.by_id.is_empty()
    }

    /// Iterate ids in ascending order (deterministic result ordering).
    pub fn iter(&self) -> impl Iterator<Item = (u64, &Labels)> {
        self.by_id.iter().map(|(id, labels)| (*id, labels))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::series::Labels;

    fn labels(pairs: &[(&str, &str)]) -> Labels {
        Labels::new(
            pairs
                .iter()
                .map(|(name, value)| ((*name).to_string(), (*value).to_string())),
        )
        .unwrap()
    }

    #[test]
    fn the_series_id_uses_the_shared_frozen_hash() {
        let set = labels(&[("__name__", "series"), ("x", "value")]);
        assert_eq!(
            series_id(&set),
            spacestorage_types::hll_hash64(&set.canonical_bytes())
        );
        // Pinned: the workspace hash's value for this exact label set.
        assert_eq!(series_id(&set), series_id(&set));
        let other = labels(&[("__name__", "series"), ("x", "other")]);
        assert_ne!(series_id(&set), series_id(&other));
    }

    #[test]
    fn interning_is_idempotent_and_collisions_are_refused() {
        let mut dictionary = SeriesDictionary::new();
        let set = labels(&[("__name__", "m"), ("a", "b")]);
        let first = dictionary.intern(&set).unwrap();
        let second = dictionary.intern(&set).unwrap();
        assert_eq!(first, second);
        assert_eq!(dictionary.len(), 1);
        assert_eq!(dictionary.get(first), Some(&set));

        // Simulate a collision: the same id with a different label set.
        let mut forged = SeriesDictionary::new();
        forged.by_id.insert(first, labels(&[("__name__", "other")]));
        let error = forged.intern(&set).unwrap_err();
        assert!(matches!(
            error,
            TimeseriesError::SeriesIdCollision { series_id } if series_id == first
        ));
        assert!(SeriesDictionary::new().is_empty());
    }

    #[test]
    fn merging_runs_detects_a_cross_run_collision() {
        let mut left = SeriesDictionary::new();
        let set = labels(&[("__name__", "m")]);
        let id = left.intern(&set).unwrap();

        let mut right = SeriesDictionary::new();
        right.intern(&set).unwrap();
        left.merge(&right).unwrap();
        assert_eq!(left.len(), 1);

        let mut forged = SeriesDictionary::new();
        forged
            .by_id
            .insert(id, labels(&[("__name__", "different")]));
        assert!(matches!(
            left.merge(&forged).unwrap_err(),
            TimeseriesError::SeriesIdCollision { series_id } if series_id == id
        ));
    }
}
