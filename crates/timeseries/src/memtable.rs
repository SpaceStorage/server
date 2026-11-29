//! Sorted in-memory buffer per partition group (`021` FR-030; data-model §6;
//! R17).
//!
//! The buffer is a `BTreeMap<(series_id, ts), MemEntry>`, so iteration is ordered
//! by series and then by time and a range scan never sorts. Byte accounting and
//! the oldest timestamp drive the two flush triggers (size and age).
//!
//! ## Locking
//!
//! [`MemTable`] owns no locks. The engine wraps it in a `parking_lot::Mutex` and
//! only ever takes that lock inside a synchronous, short scope: validation reads,
//! the insert after the WAL append, and the flush swap. The guard is never held
//! across an `.await`; the flush itself runs on the blocking pool through
//! [`crate::blocking::offload`].
//!
//! ## Flush state machine
//!
//! `Empty → Accumulating → Flushing (blocking pool) → Empty`. A flush writes one
//! L0 part and advances `flushed_lsn`; the WAL prefix is only truncated after the
//! part is durable (`021` data-model §6). Phase 3 has no parts yet, so a flush
//! produces an in-memory [`SortedRun`] and the truncation remains guarded.

use std::collections::BTreeMap;

use crate::error::TimeseriesError;
use crate::index::postings::LabelIndex;
use crate::model::options::DedupRule;
use crate::model::sample::{Exemplar, NO_EXPIRY_MS, Sample, SampleValue};
use crate::series_id::SeriesDictionary;

/// The flush state machine (`021` data-model §6).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FlushState {
    /// Nothing buffered.
    Empty,
    /// Writes are accepted.
    Accumulating,
    /// A flush owns the contents; new writes wait for the swap.
    Flushing,
}

impl FlushState {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Empty => "empty",
            Self::Accumulating => "accumulating",
            Self::Flushing => "flushing",
        }
    }
}

/// What an insert did (`021` FR-052).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum InsertOutcome {
    /// A new `(series, ts)` entry.
    Inserted,
    /// An existing entry was replaced by a newer write ordinal.
    Replaced,
    /// An existing entry won; the incoming sample was ignored.
    KeptExisting,
}

/// The deterministic duplicate resolution (`021` FR-052; T127).
///
/// This is the **single** dedup decision, shared by the MemTable insert, the WAL
/// replay and the merge, so the three sites cannot disagree about the winner.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DedupOutcome {
    /// The stored sample wins.
    KeepExisting,
    /// The incoming sample replaces the stored one.
    TakeIncoming,
    /// The rule refuses the incoming sample.
    Refuse,
}

/// Resolve a duplicate `(series, ts)` under `rule` by write ordinal.
///
/// `last_write_wins` keeps the highest ordinal, `first_write_wins` the lowest,
/// and `reject_newer` refuses an incoming strictly newer write. Replaying the
/// same ordinal is never a refusal, so replay is idempotent (`021` R6).
pub fn resolve(rule: DedupRule, existing_ordinal: u64, incoming_ordinal: u64) -> DedupOutcome {
    match rule {
        DedupRule::LastWriteWins => {
            if incoming_ordinal >= existing_ordinal {
                DedupOutcome::TakeIncoming
            } else {
                DedupOutcome::KeepExisting
            }
        }
        DedupRule::FirstWriteWins => DedupOutcome::KeepExisting,
        DedupRule::RejectNewer => {
            if incoming_ordinal > existing_ordinal {
                DedupOutcome::Refuse
            } else {
                DedupOutcome::KeepExisting
            }
        }
    }
}

/// One buffered sample plus its write ordinal (`021` data-model §4/§6).
///
/// The buffered row is the same shape as [`Sample`] plus the write ordinal: a
/// plain float entry is **40 bytes** (`value` 16 + `ordinal` 8 + packed expiry 8
/// + boxed exemplar 8) so the `ts-perf-v1` fixture's 4.4 M buffered rows do not
/// carry the histogram buckets or the exemplar inline (`021` T223). The packed
/// expiry uses the same [`NO_EXPIRY_MS`] sentinel as [`Sample`].
#[derive(Debug, Clone, PartialEq)]
pub struct MemEntry {
    pub value: SampleValue,
    pub ordinal: u64,
    expires_at_ms: i64,
    /// The trace exemplar stored with this sample, when the container opted in
    /// (`021` US7), out of line (`021` T223).
    pub exemplar: Option<Box<Exemplar>>,
}

impl MemEntry {
    fn new(
        value: SampleValue,
        ordinal: u64,
        expires_at: Option<i64>,
        exemplar: Option<Exemplar>,
    ) -> Self {
        Self {
            value,
            ordinal,
            expires_at_ms: expires_at.unwrap_or(NO_EXPIRY_MS),
            exemplar: exemplar.map(Box::new),
        }
    }

    /// The absolute per-row TTL expiry, or `None` when the row never expires
    /// (`021` FR-054).
    pub fn expires_at(&self) -> Option<i64> {
        (self.expires_at_ms != NO_EXPIRY_MS).then_some(self.expires_at_ms)
    }

    /// Whether this buffered row has expired at `now`.
    pub fn is_expired(&self, now: i64) -> bool {
        self.expires_at()
            .is_some_and(|expires_at| expires_at <= now)
    }

    fn bytes(&self) -> u64 {
        // key (8 + 8) + ordinal (8) + expiry (8) + value payload.
        let payload = match &self.value {
            SampleValue::F64(_) | SampleValue::I64(_) => 8,
            SampleValue::Bool(_) => 1,
            SampleValue::Str(value) => value.len() as u64,
            SampleValue::Histogram(histogram) => {
                8 + 8
                    + 4
                    + 8
                    + 8
                    + (histogram.positive_spans.len() * 8
                        + histogram.positive_deltas.len() * 8
                        + histogram.negative_spans.len() * 8
                        + histogram.negative_deltas.len() * 8) as u64
            }
            SampleValue::Stale => 0,
        };
        let exemplar = self
            .exemplar
            .as_ref()
            .map(|exemplar| {
                (exemplar
                    .labels
                    .iter()
                    .map(|(name, value)| name.len() + value.len())
                    .sum::<usize>()
                    + 8
                    + 8
                    + exemplar.trace_id.as_ref().map_or(0, String::len)
                    + 16) as u64
            })
            .unwrap_or(0);
        16 + 8 + 8 + payload + exemplar
    }
}

/// The outcome of one hybrid (`Recent`-tier) tiering pass (`021` FR-036/T231).
#[derive(Debug, Default)]
pub struct HybridFlush {
    /// The runs aged into parts, one per time partition, ordered by epoch.
    pub runs: Vec<(i64, SortedRun)>,
    /// The highest write ordinal among the aged samples; the WAL prefix up to
    /// it is covered by the durable part.
    pub watermark: u64,
    /// Samples still buffered at or after the cut-off (the memory tier).
    pub recent_samples: usize,
    /// Accounted bytes of the samples still buffered.
    pub recent_bytes: u64,
    /// Whether the window's own samples exceeded the memory tier's byte budget
    /// and its oldest ones were aged into parts.
    pub memory_exhausted: bool,
}

/// The sorted write buffer (`021` FR-030).
#[derive(Debug)]
pub struct MemTable {
    entries: BTreeMap<(u64, i64), MemEntry>,
    bytes: u64,
    labels: SeriesDictionary,
    /// The incremental label index of the buffered series, so an unflushed write
    /// is visible to a query (`021` T073; FR-032).
    index: LabelIndex,
    threshold_bytes: u64,
    max_age_ms: i64,
    oldest_ts: Option<i64>,
    newest_ts: Option<i64>,
    flushed_lsn: u64,
    max_ordinal: u64,
    state: FlushState,
}

impl Default for MemTable {
    fn default() -> Self {
        Self::new(
            crate::model::options::DEFAULT_MEMTABLE_THRESHOLD_BYTES,
            DEFAULT_MAX_AGE_MS,
        )
    }
}

/// Default age trigger: a buffered sample older than one hour asks for a flush.
pub const DEFAULT_MAX_AGE_MS: i64 = 3_600_000;

impl MemTable {
    pub fn new(threshold_bytes: u64, max_age_ms: i64) -> Self {
        Self {
            entries: BTreeMap::new(),
            bytes: 0,
            labels: SeriesDictionary::new(),
            index: LabelIndex::new(),
            threshold_bytes,
            max_age_ms,
            oldest_ts: None,
            newest_ts: None,
            flushed_lsn: 0,
            max_ordinal: 0,
            state: FlushState::Empty,
        }
    }

    pub fn state(&self) -> FlushState {
        self.state
    }

    pub fn len(&self) -> usize {
        self.entries.len()
    }

    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }

    /// Accounted bytes; the size-based flush trigger reads this.
    pub fn bytes(&self) -> u64 {
        self.bytes
    }

    /// The oldest buffered timestamp; the age-based flush trigger reads this.
    pub fn oldest_ts(&self) -> Option<i64> {
        self.oldest_ts
    }

    pub fn newest_ts(&self) -> Option<i64> {
        self.newest_ts
    }

    /// The forward dictionary of series first seen in this buffer (`021`
    /// data-model §6: new series only).
    pub fn labels(&self) -> &SeriesDictionary {
        &self.labels
    }

    /// Intern a label set; a series already buffered is not re-registered.
    pub fn intern_labels(
        &mut self,
        labels: &crate::model::series::Labels,
    ) -> Result<u64, TimeseriesError> {
        let id = self.labels.intern(labels)?;
        // The same id with a different label set is refused by both, so the
        // index and the dictionary can never disagree (`021` R8).
        self.index.insert(id, labels)?;
        Ok(id)
    }

    /// The incremental label index of the buffered series (`021` T073).
    pub fn index(&self) -> &LabelIndex {
        &self.index
    }

    /// The highest write ordinal the buffer has seen.
    pub fn max_ordinal(&self) -> u64 {
        self.max_ordinal
    }

    /// The WAL prefix watermark the last flush made durable (`021` data-model §6).
    pub fn flushed_lsn(&self) -> u64 {
        self.flushed_lsn
    }

    /// The newest timestamp already buffered for one series — the out-of-order
    /// gate reads this.
    pub fn newest_ts_for(&self, series_id: u64) -> Option<i64> {
        self.entries
            .range((series_id, i64::MIN)..=(series_id, i64::MAX))
            .next_back()
            .map(|((_, ts), _)| *ts)
    }

    /// Insert one sample under the container's dedup rule (`021` FR-052).
    ///
    /// The caller has already validated the timestamp, the label set and the
    /// domain. The ordinal is the WAL LSN, so replay is idempotent: a replayed
    /// record with the same ordinal is a no-op under `last_write_wins` and a
    /// refusal under `reject_newer`.
    pub fn insert(
        &mut self,
        series_id: u64,
        ts: i64,
        value: SampleValue,
        ordinal: u64,
        dedup: DedupOptions,
    ) -> Result<InsertOutcome, TimeseriesError> {
        self.insert_with(series_id, ts, None, value, ordinal, dedup)
    }

    /// Insert with an absolute per-row TTL expiry (`021` FR-054).
    pub fn insert_with(
        &mut self,
        series_id: u64,
        ts: i64,
        expires_at: Option<i64>,
        value: SampleValue,
        ordinal: u64,
        dedup: DedupOptions,
    ) -> Result<InsertOutcome, TimeseriesError> {
        self.insert_full(series_id, ts, expires_at, None, value, ordinal, dedup)
    }

    /// Insert with a per-row TTL and an optional exemplar (`021` US7).
    pub fn insert_with_exemplar(
        &mut self,
        series_id: u64,
        ts: i64,
        expires_at: Option<i64>,
        exemplar: Option<Exemplar>,
        value: SampleValue,
        ordinal: u64,
        dedup: DedupOptions,
    ) -> Result<InsertOutcome, TimeseriesError> {
        self.insert_full(series_id, ts, expires_at, exemplar, value, ordinal, dedup)
    }

    fn insert_full(
        &mut self,
        series_id: u64,
        ts: i64,
        expires_at: Option<i64>,
        exemplar: Option<Exemplar>,
        value: SampleValue,
        ordinal: u64,
        dedup: DedupOptions,
    ) -> Result<InsertOutcome, TimeseriesError> {
        if self.state == FlushState::Flushing {
            return Err(TimeseriesError::UnsupportedWindow {
                window: "memtable flushing".into(),
                supported: "wait for the flush swap".into(),
            });
        }
        let key = (series_id, ts);
        match self.entries.get(&key) {
            // The single shared decision (`memtable::resolve`), so insert, replay
            // and merge agree (`021` T127).
            Some(existing) if dedup.enabled => match resolve(dedup.rule, existing.ordinal, ordinal)
            {
                DedupOutcome::TakeIncoming => {
                    self.replace(key, expires_at, exemplar, value, ordinal);
                    Ok(InsertOutcome::Replaced)
                }
                DedupOutcome::KeepExisting => Ok(InsertOutcome::KeptExisting),
                DedupOutcome::Refuse => Err(TimeseriesError::DuplicateSample {
                    series: series_id.to_string(),
                    ts,
                }),
            },
            Some(_) => {
                // Dedup disabled: the newest write wins.
                self.replace(key, expires_at, exemplar, value, ordinal);
                Ok(InsertOutcome::Replaced)
            }
            None => {
                let entry = MemEntry::new(value, ordinal, expires_at, exemplar);
                self.bytes += entry.bytes();
                self.oldest_ts = Some(self.oldest_ts.map_or(ts, |old| old.min(ts)));
                self.newest_ts = Some(self.newest_ts.map_or(ts, |old| old.max(ts)));
                self.max_ordinal = self.max_ordinal.max(ordinal);
                self.entries.insert(key, entry);
                self.state = FlushState::Accumulating;
                Ok(InsertOutcome::Inserted)
            }
        }
    }

    fn replace(
        &mut self,
        key: (u64, i64),
        expires_at: Option<i64>,
        exemplar: Option<Exemplar>,
        value: SampleValue,
        ordinal: u64,
    ) {
        let entry = MemEntry::new(value, ordinal, expires_at, exemplar);
        if let Some(old) = self.entries.insert(key, entry) {
            self.bytes = self.bytes.saturating_sub(old.bytes());
        }
        self.bytes += self.entries.get(&key).map(MemEntry::bytes).unwrap_or(0);
        self.max_ordinal = self.max_ordinal.max(ordinal);
        self.state = FlushState::Accumulating;
    }

    /// Whether the size or age trigger asks for a flush (`021` FR-030).
    pub fn should_flush(&self, now: i64) -> bool {
        if self.entries.is_empty() {
            return false;
        }
        if self.bytes >= self.threshold_bytes {
            return true;
        }
        self.oldest_ts
            .is_some_and(|oldest| now.saturating_sub(oldest) >= self.max_age_ms)
    }

    /// Run the flush state machine: `Accumulating → Flushing → Empty` and return
    /// the drained run. The caller performs this on the blocking pool.
    pub fn flush(&mut self, flushed_lsn: u64) -> Option<SortedRun> {
        let drained = self.drain(flushed_lsn)?;
        Some(SortedRun::from_entries(
            drained.entries,
            drained.labels,
            drained.bytes,
            drained.watermark,
        ))
    }

    /// Drain the buffer and cut it into one run **per time partition**, so a
    /// flush produces parts that retention can drop whole (`021` T135/T139;
    /// FR-031/FR-033).
    ///
    /// The returned vector is ordered by epoch. Every run carries the buffer's
    /// full label dictionary, so a part's label index is reproducible from the
    /// part alone; a partition with no samples is never returned.
    pub fn flush_partitioned(
        &mut self,
        flushed_lsn: u64,
        interval_ms: i64,
    ) -> Vec<(i64, SortedRun)> {
        let Some(drained) = self.drain(flushed_lsn) else {
            return Vec::new();
        };
        let mut by_epoch: BTreeMap<i64, BTreeMap<(u64, i64), MemEntry>> = BTreeMap::new();
        for (key @ (_, ts), entry) in drained.entries {
            by_epoch
                .entry(crate::partition::epoch_of(ts, interval_ms))
                .or_default()
                .insert(key, entry);
        }
        by_epoch
            .into_iter()
            .map(|(epoch, entries)| {
                let bytes = entries.values().map(MemEntry::bytes).sum();
                let run = SortedRun::from_entries(
                    entries,
                    drained.labels.clone(),
                    bytes,
                    drained.watermark,
                );
                (epoch, run)
            })
            .collect()
    }

    /// The hybrid (`Recent`-tier) tiering pass (`021` FR-036/T231).
    ///
    /// Samples whose timestamp is **older** than `cutoff_ts` are drained into
    /// parts; samples at or after the cut-off stay buffered and remain the
    /// memory tier's contents. The split is safe for WAL replay because two
    /// extra rules keep a buffered sample from depending on a retired prefix:
    ///
    /// * the watermark is the highest ordinal **among the drained entries**, not
    ///   the buffer's highest ordinal, so the WAL prefix retires exactly up to
    ///   what a part now covers; and
    /// * the write ordinal is per append batch, so every buffered sample whose
    ///   ordinal is at or below that watermark is drained with it. A batch that
    ///   straddles the window is therefore aged as a whole rather than leaving a
    ///   recent-window sample behind on a prefix that is about to be truncated.
    ///
    /// When the recent window alone exceeds `capacity_bytes`, the oldest
    /// in-window samples are aged too, so the memory tier never silently exceeds
    /// its configured byte budget; that is reported as `memory_exhausted`.
    ///
    /// The buffer's label dictionary and incremental index are kept: they are a
    /// forward-only superset that now also describes series living in parts,
    /// which the pinned union with the part indexes already handles.
    pub fn flush_hybrid(
        &mut self,
        cutoff_ts: i64,
        interval_ms: i64,
        capacity_bytes: u64,
    ) -> HybridFlush {
        if self.state == FlushState::Flushing {
            return HybridFlush::default();
        }
        if self.entries.is_empty() {
            self.state = FlushState::Empty;
            return HybridFlush::default();
        }
        let mut aged: BTreeMap<(u64, i64), MemEntry> = BTreeMap::new();
        let mut recent: BTreeMap<(u64, i64), MemEntry> = BTreeMap::new();
        for (key, entry) in std::mem::take(&mut self.entries) {
            if key.1 < cutoff_ts {
                aged.insert(key, entry);
            } else {
                recent.insert(key, entry);
            }
        }
        let mut recent_bytes: u64 = recent.values().map(MemEntry::bytes).sum();
        let mut memory_exhausted = false;
        // The memory tier holds the window up to its byte budget: the oldest
        // in-window samples overflow into parts, newest first kept resident.
        while recent_bytes > capacity_bytes {
            let Some(key) = recent
                .iter()
                .min_by_key(|((_, ts), _)| *ts)
                .map(|(key, _)| *key)
            else {
                break;
            };
            if let Some(entry) = recent.remove(&key) {
                recent_bytes = recent_bytes.saturating_sub(entry.bytes());
                aged.insert(key, entry);
                memory_exhausted = true;
            }
        }
        let watermark = aged.values().map(|entry| entry.ordinal).max().unwrap_or(0);
        // Batch closure: a buffered sample may not depend on a prefix the part
        // is about to retire (the ordinal is the batch's WAL LSN).
        if watermark > 0 {
            let dependents: Vec<(u64, i64)> = recent
                .iter()
                .filter(|(_, entry)| entry.ordinal <= watermark)
                .map(|(key, _)| *key)
                .collect();
            for key in dependents {
                if let Some(entry) = recent.remove(&key) {
                    recent_bytes = recent_bytes.saturating_sub(entry.bytes());
                    aged.insert(key, entry);
                }
            }
        }

        let mut runs: Vec<(i64, SortedRun)> = Vec::new();
        if !aged.is_empty() {
            let mut by_epoch: BTreeMap<i64, BTreeMap<(u64, i64), MemEntry>> = BTreeMap::new();
            for (key, entry) in aged {
                by_epoch
                    .entry(crate::partition::epoch_of(key.1, interval_ms))
                    .or_default()
                    .insert(key, entry);
            }
            for (epoch, entries) in by_epoch {
                let bytes = entries.values().map(MemEntry::bytes).sum();
                runs.push((
                    epoch,
                    SortedRun::from_entries(
                        entries,
                        self.labels.clone(),
                        bytes,
                        watermark,
                    ),
                ));
            }
            self.flushed_lsn = self.flushed_lsn.max(watermark);
        }

        self.bytes = recent_bytes;
        self.oldest_ts = recent.keys().map(|(_, ts)| *ts).min();
        self.newest_ts = recent.keys().map(|(_, ts)| *ts).max();
        self.max_ordinal = recent.values().map(|entry| entry.ordinal).max().unwrap_or(0);
        self.entries = recent;
        self.state = if self.entries.is_empty() {
            FlushState::Empty
        } else {
            FlushState::Accumulating
        };
        HybridFlush {
            runs,
            watermark,
            recent_samples: self.entries.len(),
            recent_bytes: self.bytes,
            memory_exhausted,
        }
    }

    /// The number of buffered samples at or after `cutoff_ts` and their
    /// accounted bytes — the live residency of the hybrid memory tier
    /// (`021` FR-036/T231).
    pub fn recent_stats(&self, cutoff_ts: i64) -> (usize, u64) {
        let mut samples = 0usize;
        let mut bytes = 0u64;
        for ((_, ts), entry) in &self.entries {
            if *ts >= cutoff_ts {
                samples += 1;
                bytes += entry.bytes();
            }
        }
        (samples, bytes)
    }

    /// Take the whole buffer: entries, dictionary, accounted bytes and the
    /// advanced watermark. Leaves the buffer `Empty`.
    fn drain(&mut self, flushed_lsn: u64) -> Option<Drained> {
        if self.entries.is_empty() {
            self.state = FlushState::Empty;
            return None;
        }
        self.state = FlushState::Flushing;
        let entries = std::mem::take(&mut self.entries);
        let labels = std::mem::replace(&mut self.labels, SeriesDictionary::new());
        // The run rebuilds its index from this part's own dictionary, so the
        // part index is reproducible from the part (`021` T082); the incremental
        // buffer index is dropped with the buffer.
        let index = std::mem::take(&mut self.index);
        drop(index);
        let bytes = self.bytes;
        let watermark = self.max_ordinal.max(flushed_lsn);
        self.bytes = 0;
        self.oldest_ts = None;
        self.newest_ts = None;
        self.max_ordinal = 0;
        self.flushed_lsn = self.flushed_lsn.max(watermark);
        self.state = FlushState::Empty;
        Some(Drained {
            entries,
            labels,
            bytes,
            watermark,
        })
    }

    /// Advance the durable watermark after a part lands (`021` FR-080).
    pub fn advance_flushed_lsn(&mut self, lsn: u64) {
        self.flushed_lsn = self.flushed_lsn.max(lsn);
    }

    /// Iterate the buffer in `(series_id, ts)` order (used by tests and the flush).
    pub fn iter(&self) -> impl Iterator<Item = (u64, i64, &MemEntry)> {
        self.entries
            .iter()
            .map(|((series_id, ts), entry)| (*series_id, *ts, entry))
    }

    /// One buffered entry.
    pub fn get(&self, series_id: u64, ts: i64) -> Option<&MemEntry> {
        self.entries.get(&(series_id, ts))
    }

    /// Remove every buffered sample a tombstone hides (`021` T162).
    ///
    /// Returns the removed sample count; the dictionary and the label index are
    /// untouched, so a series whose last buffered row was deleted stays
    /// addressable and a later sample for it is accepted normally.
    pub fn remove_hidden(&mut self, tombstones: &crate::tombstone::Tombstones) -> u64 {
        let mut removed = 0u64;
        self.entries.retain(|(series_id, ts), entry| {
            if tombstones.hidden(*series_id, *ts, entry.ordinal) {
                removed += 1;
                false
            } else {
                true
            }
        });
        if removed > 0 {
            self.bytes = self.entries.values().map(MemEntry::bytes).sum();
            self.oldest_ts = self.entries.keys().map(|(_, ts)| *ts).min();
            self.newest_ts = self.entries.keys().map(|(_, ts)| *ts).max();
            if self.entries.is_empty() {
                self.state = FlushState::Empty;
            }
        }
        removed
    }

    /// Buffered entries of one series with `from <= ts < to`.
    pub fn range(
        &self,
        series_id: u64,
        from: i64,
        to: i64,
    ) -> impl Iterator<Item = (i64, &MemEntry)> + '_ {
        self.entries
            .range((series_id, from)..(series_id, to))
            .map(|((_, ts), entry)| (*ts, entry))
    }
}

/// Dedup knobs handed to [`MemTable::insert`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct DedupOptions {
    pub enabled: bool,
    pub rule: DedupRule,
}

impl From<crate::model::options::DedupOptions> for DedupOptions {
    fn from(options: crate::model::options::DedupOptions) -> Self {
        Self {
            enabled: options.enabled,
            rule: options.rule,
        }
    }
}

/// One flushed sorted run: per-series ascending samples plus the labels the
/// buffer first saw (`021` data-model §6/§8).
#[derive(Debug, Clone, Default, PartialEq)]
pub struct SortedRun {
    pub series: BTreeMap<u64, Vec<Sample>>,
    pub labels: SeriesDictionary,
    /// This part's own label index, rebuilt from `labels` at flush (`021`
    /// T072/T082).
    pub index: LabelIndex,
    pub bytes: u64,
    /// The highest write ordinal the run contains.
    pub flushed_lsn: u64,
    /// The oldest sample timestamp in the run.
    pub min_ts: Option<i64>,
    /// The newest sample timestamp in the run.
    pub max_ts: Option<i64>,
}

/// The drained MemTable state a flush turns into parts.
struct Drained {
    entries: BTreeMap<(u64, i64), MemEntry>,
    labels: SeriesDictionary,
    bytes: u64,
    watermark: u64,
}

impl SortedRun {
    fn from_entries(
        entries: BTreeMap<(u64, i64), MemEntry>,
        labels: SeriesDictionary,
        bytes: u64,
        flushed_lsn: u64,
    ) -> Self {
        let mut series: BTreeMap<u64, Vec<Sample>> = BTreeMap::new();
        for ((series_id, ts), entry) in entries {
            let expires_at = entry.expires_at();
            let mut sample = Sample::new(ts, entry.value).with_ordinal(entry.ordinal);
            sample.exemplar = entry.exemplar;
            sample.set_expires_at(expires_at);
            series.entry(series_id).or_default().push(sample);
        }
        Self::from_series(series, labels, bytes, flushed_lsn)
    }

    /// Build a run from already-sorted per-series samples (`021` T135/T136).
    ///
    /// This is the seam the part reader and the merge use: the part format is
    /// decoded into exactly this shape, so an in-memory part and a re-read part
    /// are indistinguishable to every read path.
    pub fn from_series(
        mut series: BTreeMap<u64, Vec<Sample>>,
        labels: SeriesDictionary,
        bytes: u64,
        flushed_lsn: u64,
    ) -> Self {
        // A flushed run is built by pushing into a per-series `Vec`, and the
        // doubling growth leaves up to 2× capacity slack for 8,640-sample
        // series. Trim it once, here, so the resident L0 set tracks the sample
        // data rather than the growth history (T224).
        for samples in series.values_mut() {
            samples.shrink_to_fit();
        }
        let min_ts = series
            .values()
            .flat_map(|samples| samples.first())
            .map(|s| s.ts)
            .min();
        let max_ts = series
            .values()
            .flat_map(|samples| samples.last())
            .map(|s| s.ts)
            .max();
        Self {
            series,
            labels,
            index: LabelIndex::new(),
            bytes,
            flushed_lsn,
            min_ts,
            max_ts,
        }
    }

    pub fn is_empty(&self) -> bool {
        self.series.is_empty()
    }

    /// Total samples in the run.
    pub fn samples(&self) -> usize {
        self.series.values().map(Vec::len).sum()
    }

    /// Series ids in ascending order.
    pub fn series_ids(&self) -> impl Iterator<Item = u64> + '_ {
        self.series.keys().copied()
    }

    /// Samples of one series with `from <= ts < to`, in ascending time order.
    pub fn range(&self, series_id: u64, from: i64, to: i64) -> impl Iterator<Item = &Sample> {
        self.series
            .get(&series_id)
            .into_iter()
            .flat_map(|samples| samples.iter())
            .filter(move |sample| from <= sample.ts && sample.ts < to)
    }

    /// The newest sample of one series at or before `at` and not older than
    /// `at - lookback`, **including** a stale marker (`021` FR-119).
    ///
    /// Staleness is decided by the caller: the instant path takes this sample and
    /// a marker ends the series' contribution. Scanning past a marker to an older
    /// value would resurrect a series Prometheus has already declared stale, so
    /// this accessor never filters.
    pub fn last(&self, series_id: u64, at: i64, lookback_ms: i64) -> Option<&Sample> {
        self.series
            .get(&series_id)?
            .iter()
            .rev()
            .find(|sample| sample.ts <= at && sample.ts >= at - lookback_ms)
    }

    /// The newest non-stale timestamp of one series, used only by `last`.
    pub fn newest_ts(&self, series_id: u64) -> Option<i64> {
        self.series
            .get(&series_id)?
            .iter()
            .rev()
            .find(|sample| !sample.is_stale())
            .map(|sample| sample.ts)
    }
}

/// A flush batch is a sorted run; the alias names the flush side of the seam
/// (`021` T051).
pub type FlushBatch = SortedRun;

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::options::DedupRule;

    fn dedup(rule: DedupRule) -> DedupOptions {
        DedupOptions {
            enabled: true,
            rule,
        }
    }

    #[test]
    fn entries_are_ordered_by_series_then_timestamp() {
        let mut table = MemTable::new(1 << 20, DEFAULT_MAX_AGE_MS);
        for (series, ts) in [(9u64, 30i64), (3, 20), (9, 10), (3, 5)] {
            table
                .insert(
                    series,
                    ts,
                    SampleValue::F64(ts as f64),
                    1,
                    dedup(DedupRule::LastWriteWins),
                )
                .unwrap();
        }
        let order: Vec<(u64, i64)> = table.iter().map(|(id, ts, _)| (id, ts)).collect();
        assert_eq!(order, vec![(3, 5), (3, 20), (9, 10), (9, 30)]);
        assert_eq!(table.newest_ts_for(3), Some(20));
        assert_eq!(table.newest_ts_for(9), Some(30));
        assert_eq!(table.newest_ts_for(4), None);
    }

    #[test]
    fn byte_accounting_tracks_inserts_and_replacements() {
        let mut table = MemTable::new(1 << 20, DEFAULT_MAX_AGE_MS);
        assert_eq!(table.bytes(), 0);
        table
            .insert(
                1,
                10,
                SampleValue::F64(1.0),
                1,
                dedup(DedupRule::LastWriteWins),
            )
            .unwrap();
        let one = table.bytes();
        assert!(one >= 24);
        table
            .insert(
                1,
                20,
                SampleValue::string("a long value"),
                2,
                dedup(DedupRule::LastWriteWins),
            )
            .unwrap();
        assert!(table.bytes() > one);

        // Replacing a long string with a short float shrinks the accounting.
        let before = table.bytes();
        table
            .insert(
                1,
                20,
                SampleValue::F64(2.0),
                3,
                dedup(DedupRule::LastWriteWins),
            )
            .unwrap();
        assert!(table.bytes() < before);
        assert_eq!(table.len(), 2);
    }

    #[test]
    fn the_size_and_age_triggers_ask_for_a_flush() {
        let mut table = MemTable::new(64, DEFAULT_MAX_AGE_MS);
        assert!(!table.should_flush(1_000));
        table
            .insert(
                1,
                1_000,
                SampleValue::F64(1.0),
                1,
                dedup(DedupRule::LastWriteWins),
            )
            .unwrap();
        // Below the size threshold and young enough.
        assert!(!table.should_flush(2_000));
        let mut big = MemTable::new(8, DEFAULT_MAX_AGE_MS);
        big.insert(
            1,
            1_000,
            SampleValue::F64(1.0),
            1,
            dedup(DedupRule::LastWriteWins),
        )
        .unwrap();
        assert!(big.should_flush(1_000), "size trigger");

        // Age trigger.
        let mut aged = MemTable::new(1 << 20, 60_000);
        aged.insert(
            2,
            1_000,
            SampleValue::F64(1.0),
            1,
            dedup(DedupRule::LastWriteWins),
        )
        .unwrap();
        assert_eq!(aged.oldest_ts(), Some(1_000));
        assert!(!aged.should_flush(1_000 + 59_999));
        assert!(aged.should_flush(1_000 + 60_000));
    }

    #[test]
    fn the_forward_dictionary_holds_new_series_only() {
        let labels =
            crate::model::series::Labels::new([("__name__".to_string(), "m".to_string())]).unwrap();
        let mut table = MemTable::new(1 << 20, DEFAULT_MAX_AGE_MS);
        let first = table.intern_labels(&labels).unwrap();
        let second = table.intern_labels(&labels).unwrap();
        assert_eq!(first, second);
        assert_eq!(table.labels().len(), 1);
        let other =
            crate::model::series::Labels::new([("__name__".to_string(), "other".to_string())])
                .unwrap();
        table.intern_labels(&other).unwrap();
        assert_eq!(table.labels().len(), 2);
    }

    #[test]
    fn the_dedup_rules_pick_the_deterministic_winner() {
        let mut last = MemTable::new(1 << 20, DEFAULT_MAX_AGE_MS);
        assert_eq!(
            last.insert(
                1,
                10,
                SampleValue::F64(1.0),
                5,
                dedup(DedupRule::LastWriteWins)
            )
            .unwrap(),
            InsertOutcome::Inserted
        );
        assert_eq!(
            last.insert(
                1,
                10,
                SampleValue::F64(2.0),
                6,
                dedup(DedupRule::LastWriteWins)
            )
            .unwrap(),
            InsertOutcome::Replaced
        );
        // An older ordinal does not overwrite a newer one.
        assert_eq!(
            last.insert(
                1,
                10,
                SampleValue::F64(3.0),
                4,
                dedup(DedupRule::LastWriteWins)
            )
            .unwrap(),
            InsertOutcome::KeptExisting
        );
        let (_, _, entry) = last.iter().next().unwrap();
        assert_eq!(entry.value, SampleValue::F64(2.0));
        assert_eq!(entry.ordinal, 6);

        let mut first = MemTable::new(1 << 20, DEFAULT_MAX_AGE_MS);
        first
            .insert(
                1,
                10,
                SampleValue::F64(1.0),
                5,
                dedup(DedupRule::FirstWriteWins),
            )
            .unwrap();
        assert_eq!(
            first
                .insert(
                    1,
                    10,
                    SampleValue::F64(2.0),
                    6,
                    dedup(DedupRule::FirstWriteWins)
                )
                .unwrap(),
            InsertOutcome::KeptExisting
        );

        let mut reject = MemTable::new(1 << 20, DEFAULT_MAX_AGE_MS);
        reject
            .insert(
                1,
                10,
                SampleValue::F64(1.0),
                5,
                dedup(DedupRule::RejectNewer),
            )
            .unwrap();
        let refused = reject
            .insert(
                1,
                10,
                SampleValue::F64(2.0),
                6,
                dedup(DedupRule::RejectNewer),
            )
            .unwrap_err();
        assert!(matches!(
            refused,
            TimeseriesError::DuplicateSample { ts: 10, .. }
        ));
        // Replaying the same ordinal is idempotent.
        assert_eq!(
            reject
                .insert(
                    1,
                    10,
                    SampleValue::F64(1.0),
                    5,
                    dedup(DedupRule::RejectNewer)
                )
                .unwrap(),
            InsertOutcome::KeptExisting
        );
    }

    #[test]
    fn a_flush_empties_the_buffer_and_advances_the_watermark() {
        let mut table = MemTable::new(1 << 20, DEFAULT_MAX_AGE_MS);
        table
            .insert(
                1,
                30,
                SampleValue::F64(1.0),
                3,
                dedup(DedupRule::LastWriteWins),
            )
            .unwrap();
        table
            .insert(
                1,
                10,
                SampleValue::F64(2.0),
                1,
                dedup(DedupRule::LastWriteWins),
            )
            .unwrap();
        assert_eq!(table.state(), FlushState::Accumulating);

        let run = table.flush(3).expect("a non-empty buffer flushes");
        assert_eq!(table.state(), FlushState::Empty);
        assert!(table.is_empty());
        assert_eq!(table.bytes(), 0);
        assert_eq!(table.oldest_ts(), None);
        assert_eq!(run.samples(), 2);
        assert_eq!(run.flushed_lsn, 3);
        assert_eq!(table.flushed_lsn(), 3);
        let times: Vec<i64> = run.range(1, 0, 100).map(|sample| sample.ts).collect();
        assert_eq!(times, vec![10, 30]);
        // Flushing an empty table is a no-op.
        assert!(table.flush(4).is_none());
        assert_eq!(table.flushed_lsn(), 3);
    }

    /// T231 (FR-036): the hybrid pass ages only what is outside the window,
    /// never strands a buffered sample on a retired prefix, and ages the oldest
    /// in-window samples when the memory tier's byte budget is exhausted.
    #[test]
    fn t231_hybrid_ages_the_window_and_reports_an_exhausted_memory_tier() {
        let mut table = MemTable::new(1 << 20, DEFAULT_MAX_AGE_MS);
        let dedup = dedup(DedupRule::LastWriteWins);
        // Batch 1 (ordinal 1) carries one outside-window and one inside-window
        // sample; the batch is aged as a whole.
        table.insert(1, 100, SampleValue::F64(1.0), 1, dedup).unwrap();
        table.insert(1, 450, SampleValue::F64(2.0), 1, dedup).unwrap();
        // Batches 2 and 3 are inside the window.
        table.insert(1, 500, SampleValue::F64(3.0), 2, dedup).unwrap();
        table.insert(1, 501, SampleValue::F64(4.0), 2, dedup).unwrap();
        table.insert(1, 600, SampleValue::F64(5.0), 3, dedup).unwrap();

        let split = table.flush_hybrid(400, 1_000, u64::MAX);
        assert!(!split.memory_exhausted, "the memory tier was not full");
        assert_eq!(split.watermark, 1, "the retired prefix is the aged batch");
        assert_eq!(split.recent_samples, 3);
        assert_eq!(split.runs.len(), 1);
        let run = &split.runs[0].1;
        let aged: Vec<i64> = run.range(1, 0, 1_000).map(|sample| sample.ts).collect();
        assert_eq!(
            aged,
            vec![100, 450],
            "the batched inside-window sample goes with its batch, never stranded"
        );
        assert_eq!(run.flushed_lsn, 1);
        assert_eq!(table.len(), 3);
        assert_eq!(table.oldest_ts(), Some(500));
        assert_eq!(table.max_ordinal(), 3);
        assert_eq!(table.recent_stats(400), (3, table.bytes()));

        // A tiny budget: the memory tier is exhausted, and its oldest in-window
        // samples are aged until the buffer fits.
        let mut small = MemTable::new(64, DEFAULT_MAX_AGE_MS);
        for (index, ts) in (500..505).enumerate() {
            small
                .insert(1, ts, SampleValue::F64(index as f64), index as u64 + 1, dedup)
                .unwrap();
        }
        let split = small.flush_hybrid(0, 1_000, 64);
        assert!(split.memory_exhausted);
        assert!(split.recent_samples < 5);
        assert!(split.recent_bytes <= 64);
        assert_eq!(
            split.recent_samples,
            small.recent_stats(0).0,
            "the reported residency is the buffer's"
        );
    }

    #[test]
    fn a_run_range_is_half_open_and_last_returns_the_newest_sample_including_a_marker() {
        let mut table = MemTable::new(1 << 20, DEFAULT_MAX_AGE_MS);
        for (ts, value) in [(10i64, 1.0f64), (20, f64::NAN), (30, 3.0)] {
            let value = if ts == 20 {
                SampleValue::Stale
            } else {
                SampleValue::F64(value)
            };
            table
                .insert(7, ts, value, ts as u64, dedup(DedupRule::LastWriteWins))
                .unwrap();
        }
        let run = table.flush(30).unwrap();
        let times: Vec<i64> = run.range(7, 10, 30).map(|sample| sample.ts).collect();
        assert_eq!(times, vec![10, 20]);
        assert_eq!(run.newest_ts(7), Some(30));
        assert_eq!(run.last(7, 30, 100).map(|sample| sample.ts), Some(30));
        // Inside a window whose newest sample is the marker, the marker itself is
        // what `last` returns; the stale decision belongs to the instant path and
        // it must never fall back to the older value.
        let marker = run.last(7, 21, 100).expect("a sample in the window");
        assert_eq!(marker.ts, 20);
        assert!(marker.is_stale(), "{marker:?}");
        assert_eq!(run.last(7, 10, 1).map(|sample| sample.ts), Some(10));
    }

    /// The critical section is a synchronous scope: a guard is taken and dropped
    /// before any `.await`, so another task can take the lock in between.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn the_parking_lot_critical_section_is_never_held_across_await() {
        use parking_lot::Mutex;
        use std::sync::Arc;

        let table = Arc::new(Mutex::new(MemTable::new(1 << 20, DEFAULT_MAX_AGE_MS)));
        {
            let mut guard = table.lock();
            guard
                .insert(
                    1,
                    10,
                    SampleValue::F64(1.0),
                    1,
                    dedup(DedupRule::LastWriteWins),
                )
                .unwrap();
            assert_eq!(guard.len(), 1);
        } // guard dropped here, before the await

        let other = Arc::clone(&table);
        let len = tokio::spawn(async move {
            let mut guard = other.lock();
            guard
                .insert(
                    1,
                    20,
                    SampleValue::F64(2.0),
                    2,
                    dedup(DedupRule::LastWriteWins),
                )
                .unwrap();
            guard.len()
        })
        .await
        .unwrap();
        assert_eq!(len, 2);

        // The flush also only takes the lock for the swap, then runs off-worker.
        let seam = crate::blocking::SeamLog::new();
        let flushed = {
            let mut guard = table.lock();
            guard.flush(2).map(|run| run.samples()).unwrap_or(0)
        };
        let seen = crate::blocking::offload(&seam, "memtable_flush", move || flushed)
            .await
            .unwrap();
        assert_eq!(seen, 2);
        assert!(seam.all_off_worker());
    }
}
