//! Optimizer passes on the blocking pool (020 T067; FR-094; constitution II).
//!
//! An optimizer pass indexes the unindexed surplus, merges data segments, and
//! vacuums tombstones, governed by the collection's [`OptimizerConfig`]
//! thresholds. The observable [`OptimizerState`] reflects the pass — the
//! segment/indexed/deleted counts a conformance test asserts (US3.6).
//!
//! Index/graph construction itself runs on the bounded blocking pool; this
//! module is the pure state machine the engine drives (no I/O, no `.await`).

use crate::model::config::OptimizerConfig;

/// The observable optimizer state of one collection (FR-094).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct OptimizerState {
    /// Data segments pending a merge.
    pub segments: usize,
    /// Points covered by the current built index.
    pub indexed_points: usize,
    /// Point contributions written since the last index build.
    pub unindexed_points: usize,
    /// Tombstones pending a vacuum.
    pub deleted_points: usize,
    /// Completed optimizer passes.
    pub passes: u64,
}

impl OptimizerState {
    pub fn new() -> Self {
        Self::default()
    }

    /// Note a write batch of `points` distinct point contributions: it appends a
    /// segment and marks those points unindexed (FR-094).
    pub fn note_write_batch(&mut self, points: usize) {
        if points == 0 {
            return;
        }
        self.segments += 1;
        self.unindexed_points += points;
    }

    /// Note a delete: the tombstone waits for a vacuum (FR-094/FR-103).
    pub fn note_delete(&mut self) {
        self.deleted_points += 1;
    }

    /// The deleted fraction of live + deleted points.
    pub fn deleted_ratio(&self, live_points: usize) -> f64 {
        let total = live_points + self.deleted_points;
        if total == 0 {
            0.0
        } else {
            self.deleted_points as f64 / total as f64
        }
    }

    /// Whether a (non-forced) pass is due under `config` (FR-094).
    pub fn should_run(&self, config: &OptimizerConfig, live_points: usize) -> bool {
        self.unindexed_points >= config.indexing_threshold
            || config
                .max_segment_count
                .is_some_and(|max| self.segments > max)
            || config
                .max_segment_size
                .is_some_and(|max| self.unindexed_points > max)
            || (self.deleted_points > 0
                && self.deleted_ratio(live_points) >= config.deleted_threshold as f64)
    }

    /// Run a pass: index the surplus, merge segments, and (when `vacuum`) drop
    /// tombstones. Returns whether a pass ran (FR-094).
    pub fn apply(&mut self, config: &OptimizerConfig, live_points: usize, force: bool) -> bool {
        if !force && !self.should_run(config, live_points) {
            return false;
        }
        self.indexed_points = live_points;
        self.unindexed_points = 0;
        if config.vacuum {
            self.deleted_points = 0;
        }
        self.segments = if self.segments == 0 { 0 } else { 1 };
        self.passes += 1;
        true
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// T067 (FR-094): thresholds trigger a pass; the pass indexes, merges, and
    /// vacuums, and the observable state reflects it.
    #[test]
    fn thresholds_trigger_and_a_pass_indexes_merges_and_vacuums() {
        let mut state = OptimizerState::new();
        let config = OptimizerConfig {
            indexing_threshold: 3,
            deleted_threshold: 0.2,
            ..OptimizerConfig::default()
        };

        state.note_write_batch(1);
        state.note_write_batch(1);
        assert!(!state.should_run(&config, 2), "under the threshold");
        state.note_write_batch(1);
        assert!(state.should_run(&config, 3), "surplus reaches the threshold");
        state.note_delete();

        assert!(state.apply(&config, 2, false));
        assert_eq!(state.indexed_points, 2);
        assert_eq!(state.unindexed_points, 0);
        assert_eq!(state.deleted_points, 0);
        assert_eq!(state.segments, 1);
        assert_eq!(state.passes, 1);
        assert_eq!(state.segments, 1);
    }

    #[test]
    fn a_forced_pass_runs_regardless_of_thresholds() {
        let mut state = OptimizerState::new();
        let config = OptimizerConfig::default();
        state.note_write_batch(1);
        assert!(!state.should_run(&config, 1));
        assert!(state.apply(&config, 1, true));
        assert_eq!(state.passes, 1);
        assert_eq!(state.segments, 1);
    }

    #[test]
    fn deleted_ratio_triggers_a_vacuum() {
        let mut state = OptimizerState::new();
        let config = OptimizerConfig {
            indexing_threshold: 1_000,
            deleted_threshold: 0.2,
            ..OptimizerConfig::default()
        };
        state.note_write_batch(10);
        state.indexed_points = 10;
        state.unindexed_points = 0;
        state.note_delete();
        state.note_delete();
        state.note_delete();
        assert!(state.should_run(&config, 7), "3/10 tombstones ≥ 0.2");
    }
}
