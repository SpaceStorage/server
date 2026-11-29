//! Per-part label inverted index (`021` T057/T072/T082; FR-032; data-model §11;
//! R7).
//!
//! The index is the mergeset-like structure the spec names: `label name →
//! label value → roaring bitmap of series ids`, plus a forward dictionary
//! `series id → canonical label set` (needed for collision detection, for the
//! `series`/labels APIs and for a fallback scan).
//!
//! Two invariants make the index trustworthy:
//!
//! 1. **Every series in the part appears in its postings and its dictionary**, so
//!    a bitmap answer is never wider or narrower than the part's contents.
//! 2. **A rebuild over the same part set is byte-identical** ([`LabelIndex::encode`]),
//!    so an index is reproducible from parts, not a drifting side file.
//!
//! The build runs on the bounded blocking pool ([`rebuild_index_offloaded`],
//! [`build_part_index_offloaded`]): it is O(series) work with allocations, and
//! constitution II forbids it on a Tokio worker.

use std::collections::BTreeMap;

use roaring::RoaringBitmap;

use crate::EngineError;
use crate::blocking::{self, SeamLog};
use crate::error::TimeseriesError;
use crate::model::series::Labels;
use crate::observability::LabelIndexSizeGauge;
use crate::series_id::SeriesDictionary;

/// The on-disk/`encode` magic of one label index (`021` data-model §11).
pub const LABEL_INDEX_MAGIC: &[u8; 6] = b"TSIDX1";

/// The per-part label inverted index (`021` data-model §11; R7).
///
/// Postings hold a **part-local ordinal** (`u32`, what a roaring bitmap can
/// address) rather than the 64-bit series id; [`Self::series_ids`] and
/// [`Self::postings`] translate back, so no caller ever handles an ordinal.
/// Ordinals are assigned in series-id order by [`Self::insert_all`], which is
/// what makes a rebuild byte-identical.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct LabelIndex {
    /// Ordinal → series id, in ordinal order.
    ids: Vec<u64>,
    /// Series id → ordinal.
    ordinals: BTreeMap<u64, u32>,
    /// `label name → label value → roaring bitmap of ordinals`.
    postings: BTreeMap<String, BTreeMap<String, RoaringBitmap>>,
    /// Ordinal → canonical label set (the forward dictionary).
    dictionary: Vec<Labels>,
}

impl LabelIndex {
    /// An empty index.
    pub fn new() -> Self {
        Self::default()
    }

    /// Intern one series (`021` FR-032).
    ///
    /// Re-interning the same id with the same labels is a no-op; the same id with
    /// a different label set is [`TimeseriesError::SeriesIdCollision`], never a
    /// merge (`021` R8).
    pub fn insert(&mut self, series_id: u64, labels: &Labels) -> Result<(), TimeseriesError> {
        if let Some(ordinal) = self.ordinals.get(&series_id) {
            if &self.dictionary[*ordinal as usize] != labels {
                return Err(TimeseriesError::SeriesIdCollision { series_id });
            }
            return Ok(());
        }
        let ordinal =
            u32::try_from(self.ids.len()).map_err(|_| TimeseriesError::EncodingNotApplicable {
                encoding: "postings".into(),
                data_kind: "series".into(),
                applicable: "fewer than 2^32 series per part".into(),
            })?;
        self.ids.push(series_id);
        self.ordinals.insert(series_id, ordinal);
        self.dictionary.push(labels.clone());
        for (name, value) in labels.iter() {
            self.postings
                .entry(name.to_string())
                .or_default()
                .entry(value.to_string())
                .or_default()
                .insert(ordinal);
        }
        Ok(())
    }

    /// Build one index from a series set, in series-id order so the bytes are
    /// reproducible (`021` T057/T082).
    pub fn insert_all(
        series: impl IntoIterator<Item = (u64, Labels)>,
    ) -> Result<Self, TimeseriesError> {
        let mut collected: Vec<(u64, Labels)> = series.into_iter().collect();
        collected.sort_by_key(|(series_id, _)| *series_id);
        let mut index = Self::new();
        for (series_id, labels) in collected {
            index.insert(series_id, &labels)?;
        }
        Ok(index)
    }

    /// Build an index from an existing forward dictionary.
    pub fn from_dictionary(dictionary: &SeriesDictionary) -> Result<Self, TimeseriesError> {
        Self::insert_all(
            dictionary
                .iter()
                .map(|(series_id, labels)| (series_id, labels.clone())),
        )
    }

    /// Union another index into this one (the query-time mergeset view).
    ///
    /// A series appearing in both is the same series; a divergent label set is a
    /// collision and is refused (`021` R8).
    pub fn merge(&mut self, other: &LabelIndex) -> Result<(), TimeseriesError> {
        for (series_id, labels) in other.series().map(|(id, labels)| (id, labels.clone())) {
            self.insert(series_id, &labels)?;
        }
        Ok(())
    }

    /// `(series id, labels)` in ordinal (series-id) order.
    pub fn series(&self) -> impl Iterator<Item = (u64, &Labels)> {
        self.ids.iter().copied().zip(self.dictionary.iter())
    }

    /// Series ids in ascending order.
    pub fn series_ids(&self) -> impl Iterator<Item = u64> + '_ {
        self.ids.iter().copied()
    }

    /// The label set of one series.
    pub fn labels(&self, series_id: u64) -> Option<&Labels> {
        let ordinal = *self.ordinals.get(&series_id)?;
        self.dictionary.get(ordinal as usize)
    }

    /// The series ids selected by one `(label, value)` postings entry, sorted.
    pub fn postings(&self, label: &str, value: &str) -> Option<Vec<u64>> {
        let bitmap = self.bitmap(label, value)?;
        Some(
            bitmap
                .iter()
                .filter_map(|ordinal| self.id_of(ordinal))
                .collect(),
        )
    }

    /// Whether the index has any postings for a label. `false` means "no part
    /// indexed this label", which is what makes a matcher fall back to a scan
    /// (`021` FR-032).
    pub fn has_label(&self, label: &str) -> bool {
        self.postings
            .get(label)
            .is_some_and(|values| !values.is_empty())
    }

    /// The label names the index knows, sorted.
    pub fn label_names(&self) -> Vec<&str> {
        self.postings
            .iter()
            .filter(|(_, values)| !values.is_empty())
            .map(|(name, _)| name.as_str())
            .collect()
    }

    /// The distinct values of one label, sorted.
    pub fn label_values(&self, label: &str) -> Vec<&str> {
        self.postings
            .get(label)
            .map(|values| values.keys().map(String::as_str).collect())
            .unwrap_or_default()
    }

    /// Every series id in the index, ascending.
    pub fn universe(&self) -> Vec<u64> {
        self.ids.clone()
    }

    /// Every series id that carries `label`, ascending.
    pub fn with_label(&self, label: &str) -> Vec<u64> {
        self.with_label_bitmap(label)
            .iter()
            .filter_map(|ordinal| self.id_of(ordinal))
            .collect()
    }

    /// Number of series in the forward dictionary.
    pub fn len(&self) -> usize {
        self.ids.len()
    }

    pub fn is_empty(&self) -> bool {
        self.ids.is_empty()
    }

    /// Number of `(label, value)` posting entries — the `index_entries` statistic.
    pub fn postings_count(&self) -> usize {
        self.postings.values().map(BTreeMap::len).sum()
    }

    /// The size the index reports as `db_ts_label_index_size_bytes` (`021`
    /// FR-100): the exact length of its deterministic encoding.
    pub fn bytes(&self) -> u64 {
        self.encode().len() as u64
    }

    /// The deterministic encoding of the whole index (`021` T057: a rebuild over
    /// the same part set is byte-identical).
    pub fn encode(&self) -> Vec<u8> {
        let mut out = Vec::new();
        out.extend_from_slice(LABEL_INDEX_MAGIC);
        write_u32(&mut out, self.postings.len() as u32);
        for (label, values) in &self.postings {
            write_bytes(&mut out, label.as_bytes(), u16::MAX as usize);
            write_u32(&mut out, values.len() as u32);
            for (value, bitmap) in values {
                write_bytes(&mut out, value.as_bytes(), u32::MAX as usize);
                bitmap
                    .serialize_into(&mut out)
                    .expect("a roaring bitmap serializes into a Vec");
            }
        }
        write_u32(&mut out, self.ids.len() as u32);
        for (ordinal, series_id) in self.ids.iter().enumerate() {
            out.extend_from_slice(&series_id.to_le_bytes());
            let labels = &self.dictionary[ordinal];
            write_u32(&mut out, labels.len() as u32);
            for (name, value) in labels.iter() {
                write_bytes(&mut out, name.as_bytes(), u16::MAX as usize);
                write_bytes(&mut out, value.as_bytes(), u32::MAX as usize);
            }
        }
        out
    }

    /// Decode an index produced by [`Self::encode`].
    pub fn decode(bytes: &[u8]) -> Result<Self, String> {
        let mut reader = Reader::new(bytes);
        if reader.take(LABEL_INDEX_MAGIC.len())? != LABEL_INDEX_MAGIC {
            return Err("unknown label-index magic".into());
        }
        let label_count = reader.u32()? as usize;
        let mut postings: BTreeMap<String, BTreeMap<String, RoaringBitmap>> = BTreeMap::new();
        for _ in 0..label_count {
            let label = reader.string(u16::MAX as usize)?;
            let value_count = reader.u32()? as usize;
            let mut values = BTreeMap::new();
            for _ in 0..value_count {
                let value = reader.string(u32::MAX as usize)?;
                let bitmap = RoaringBitmap::deserialize_from(reader.rest())
                    .map_err(|error| error.to_string())?;
                let consumed = bitmap.serialized_size();
                reader.skip(consumed)?;
                values.insert(value, bitmap);
            }
            postings.insert(label, values);
        }
        let series_count = reader.u32()? as usize;
        let mut ids = Vec::with_capacity(series_count);
        let mut ordinals = BTreeMap::new();
        let mut dictionary = Vec::with_capacity(series_count);
        for ordinal in 0..series_count {
            let series_id = reader.u64()?;
            let pair_count = reader.u32()? as usize;
            let mut pairs = Vec::with_capacity(pair_count);
            for _ in 0..pair_count {
                let name = reader.string(u16::MAX as usize)?;
                let value = reader.string(u32::MAX as usize)?;
                pairs.push((name, value));
            }
            let labels = Labels::new(pairs).map_err(|error| error.to_string())?;
            ids.push(series_id);
            ordinals.insert(series_id, ordinal as u32);
            dictionary.push(labels);
        }
        Ok(Self {
            ids,
            ordinals,
            postings,
            dictionary,
        })
    }

    /// The raw bitmap of one posting entry (crate-internal: ordinals never
    /// escape the index module).
    pub(crate) fn bitmap(&self, label: &str, value: &str) -> Option<&RoaringBitmap> {
        self.postings.get(label)?.get(value)
    }

    /// The postings of one label as `(value, bitmap)`, in value order.
    pub(crate) fn value_bitmaps<'a>(
        &'a self,
        label: &'a str,
    ) -> Option<impl Iterator<Item = (&'a str, &'a RoaringBitmap)> + 'a> {
        self.postings.get(label).map(|values| {
            values
                .iter()
                .map(|(value, bitmap)| (value.as_str(), bitmap))
        })
    }

    /// The union of every posting of one label (the "has this label" set).
    pub(crate) fn with_label_bitmap(&self, label: &str) -> RoaringBitmap {
        let mut union = RoaringBitmap::new();
        if let Some(values) = self.postings.get(label) {
            for bitmap in values.values() {
                union |= bitmap;
            }
        }
        union
    }

    /// Every ordinal in the index.
    pub(crate) fn universe_bitmap(&self) -> RoaringBitmap {
        let mut universe = RoaringBitmap::new();
        if let Some(last) = self.ids.len().checked_sub(1) {
            universe.insert_range(0..=last as u32);
        }
        universe
    }

    /// Translate a part-local ordinal back to its series id.
    pub(crate) fn id_of(&self, ordinal: u32) -> Option<u64> {
        self.ids.get(ordinal as usize).copied()
    }
}

/// Build one part's index on the bounded blocking pool — the flush-side entry
/// point (`021` T082; constitution II).
pub async fn build_part_index_offloaded(
    log: &SeamLog,
    series: Vec<(u64, Labels)>,
    gauge: Option<&LabelIndexSizeGauge>,
) -> Result<LabelIndex, EngineError> {
    build_on_pool(log, series, gauge).await
}

/// Rebuild an index over a whole part set on the bounded blocking pool
/// (`021` T082). A rebuild over the same set is byte-identical.
pub async fn rebuild_index_offloaded(
    log: &SeamLog,
    series: Vec<(u64, Labels)>,
    gauge: Option<&LabelIndexSizeGauge>,
) -> Result<LabelIndex, EngineError> {
    build_on_pool(log, series, gauge).await
}

async fn build_on_pool(
    log: &SeamLog,
    series: Vec<(u64, Labels)>,
    gauge: Option<&LabelIndexSizeGauge>,
) -> Result<LabelIndex, EngineError> {
    // The gauge is updated from inside the same blocking transition that built
    // the index, so `db_ts_label_index_size_bytes` cannot report a synthetic set.
    let gauge = gauge.cloned();
    let index = blocking::offload(log, "index_build", move || {
        let index = LabelIndex::insert_all(series)?;
        if let Some(gauge) = &gauge {
            gauge.set(index.bytes());
        }
        Ok::<LabelIndex, TimeseriesError>(index)
    })
    .await??;
    Ok(index)
}

fn write_u32(out: &mut Vec<u8>, value: u32) {
    out.extend_from_slice(&value.to_le_bytes());
}

fn write_bytes(out: &mut Vec<u8>, bytes: &[u8], max: usize) {
    debug_assert!(bytes.len() <= max);
    if max <= u16::MAX as usize {
        out.extend_from_slice(&(bytes.len() as u16).to_le_bytes());
    } else {
        out.extend_from_slice(&(bytes.len() as u32).to_le_bytes());
    }
    out.extend_from_slice(bytes);
}

struct Reader<'a> {
    data: &'a [u8],
    at: usize,
}

impl<'a> Reader<'a> {
    fn new(data: &'a [u8]) -> Self {
        Self { data, at: 0 }
    }

    fn take(&mut self, count: usize) -> Result<&'a [u8], String> {
        if self.at + count > self.data.len() {
            return Err(format!(
                "truncated label index at {}: need {count}",
                self.at
            ));
        }
        let slice = &self.data[self.at..self.at + count];
        self.at += count;
        Ok(slice)
    }

    fn skip(&mut self, count: usize) -> Result<(), String> {
        self.take(count).map(|_| ())
    }

    fn rest(&self) -> &'a [u8] {
        &self.data[self.at..]
    }

    fn u32(&mut self) -> Result<u32, String> {
        let bytes = self.take(4)?;
        Ok(u32::from_le_bytes(bytes.try_into().expect("4 bytes")))
    }

    fn u64(&mut self) -> Result<u64, String> {
        let bytes = self.take(8)?;
        Ok(u64::from_le_bytes(bytes.try_into().expect("8 bytes")))
    }

    fn string(&mut self, max: usize) -> Result<String, String> {
        let len = if max <= u16::MAX as usize {
            let bytes = self.take(2)?;
            u16::from_le_bytes([bytes[0], bytes[1]]) as usize
        } else {
            self.u32()? as usize
        };
        let bytes = self.take(len)?;
        String::from_utf8(bytes.to_vec()).map_err(|error| error.to_string())
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;
    use std::time::Duration;

    use super::*;
    use crate::blocking::{ExecContext, SeamLog};

    fn labels(pairs: &[(&str, &str)]) -> Labels {
        Labels::new(
            pairs
                .iter()
                .map(|(name, value)| ((*name).to_string(), (*value).to_string())),
        )
        .unwrap()
    }

    /// Three series: `m{job=api,host=h1}`, `m{job=api,host=h2}`, `n{job=db}`.
    fn part() -> Vec<(u64, Labels)> {
        let sets = [
            labels(&[("__name__", "m"), ("job", "api"), ("host", "h1")]),
            labels(&[("__name__", "m"), ("job", "api"), ("host", "h2")]),
            labels(&[("__name__", "n"), ("job", "db")]),
        ];
        sets.into_iter()
            .map(|set| (crate::series_id::series_id(&set), set))
            .collect()
    }

    /// T057 (FR-032; data-model §11): per-part `(label,value) → roaring` postings
    /// plus the forward dictionary, `label_names` and per-label `label_values`,
    /// and a byte-identical rebuild over the same part set.
    #[test]
    fn t057_postings_dictionary_and_a_byte_identical_rebuild() {
        let series = part();
        let index = LabelIndex::insert_all(series.clone()).unwrap();

        // One posting entry per (label, value) in the part.
        assert_eq!(index.len(), 3, "three series in the forward dictionary");
        assert_eq!(index.postings_count(), 6, "__name__×2, job×2, host×2");
        let mut expected = vec![series[0].0, series[1].0];
        expected.sort_unstable();
        assert_eq!(index.postings("__name__", "m"), Some(expected.clone()));
        assert_eq!(index.postings("job", "db"), Some(vec![series[2].0]));
        assert!(index.postings("__name__", "absent").is_none());
        assert!(!expected.contains(&series[2].0));

        // The forward dictionary is the collision detector and the label source.
        assert_eq!(index.labels(series[0].0), Some(&series[0].1));
        assert!(index.labels(0xdead).is_none());
        let mut ids = series.iter().map(|(id, _)| *id).collect::<Vec<_>>();
        ids.sort_unstable();
        assert_eq!(index.series_ids().collect::<Vec<u64>>(), ids);

        // Sorted label names and per-label values.
        assert_eq!(index.label_names(), vec!["__name__", "host", "job"]);
        assert_eq!(index.label_values("job"), vec!["api", "db"]);
        assert_eq!(index.label_values("__name__"), vec!["m", "n"]);
        assert!(index.label_values("nope").is_empty());

        // Same id with different labels is refused, never merged.
        let mut colliding = index.clone();
        let forged = labels(&[("__name__", "other")]);
        let error = colliding.insert(series[0].0, &forged).unwrap_err();
        assert!(matches!(
            error,
            TimeseriesError::SeriesIdCollision { series_id } if series_id == series[0].0
        ));

        // A rebuild over the same part set is byte-identical.
        let rebuilt = LabelIndex::insert_all(series.clone()).unwrap();
        assert_eq!(index.encode(), rebuilt.encode());
        assert_eq!(index.bytes(), rebuilt.bytes());
        assert_eq!(LabelIndex::decode(&rebuilt.encode()).unwrap(), rebuilt);
        // Insertion order does not change the bytes either.
        let mut shuffled = series.clone();
        shuffled.reverse();
        assert_eq!(
            LabelIndex::insert_all(shuffled).unwrap().encode(),
            index.encode()
        );
        // The universe is every series in the part, once.
        assert_eq!(index.universe().len(), 3);
        assert_eq!(index.with_label("host").len(), 2);
    }
    /// T082 (FR-034/FR-032/FR-100; constitution II): the full rebuild and the
    /// per-part build at flush both enter the bounded blocking pool, a rebuild
    /// over the `ts-perf-v1`-shaped part set stalls no Tokio worker beyond the
    /// pinned 50 ms, a second rebuild is byte-identical, and
    /// `db_ts_label_index_size_bytes` moves from that same transition.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn t082_index_builds_run_off_worker_stall_nothing_and_move_the_gauge() {
        let series = part();
        let log = SeamLog::new();
        let gauge = crate::observability::LabelIndexSizeGauge::new();

        // The per-part build at flush.
        let worker = std::thread::current().id();
        let built = build_part_index_offloaded(&log, series.clone(), Some(&gauge))
            .await
            .unwrap();
        assert_eq!(built.len(), 3);
        let seam = log.entries().last().cloned().unwrap();
        assert_eq!(seam.context, ExecContext::OffWorker);
        assert_ne!(seam.thread, format!("{worker:?}"));
        assert!(log.all_off_worker());
        // The gauge carries the size of the index this transition produced.
        assert_eq!(gauge.get(), built.bytes());
        assert!(gauge.get() > 0);
        assert_eq!(gauge.name(), "db_ts_label_index_size_bytes");

        // The full rebuild runs on the pool as well, and is byte-identical.
        let rebuilt = rebuild_index_offloaded(&log, series.clone(), Some(&gauge))
            .await
            .unwrap();
        assert!(log.all_off_worker());
        assert_eq!(rebuilt.encode(), built.encode());
        assert_eq!(gauge.get(), rebuilt.bytes());

        // A rebuild over the pinned fixture's part shape (`ts-perf-v1`: 512
        // series × 5 labels) must not stall a worker for 50 ms.
        let perf = perf_shaped_series();
        assert_eq!(perf.len(), 512);
        let last = log.len();
        let heartbeat = tokio::spawn(async {
            let mut previous = tokio::time::Instant::now();
            let mut worst = 0u128;
            for _ in 0..25 {
                tokio::time::sleep(Duration::from_millis(2)).await;
                let now = tokio::time::Instant::now();
                worst = worst.max(now.duration_since(previous).as_millis());
                previous = now;
            }
            worst
        });
        let perf_index = rebuild_index_offloaded(&log, perf.clone(), Some(&gauge))
            .await
            .unwrap();
        let worst_gap_ms = heartbeat.await.unwrap();
        assert!(
            worst_gap_ms < 50,
            "a rebuild over the perf part set stalled a Tokio worker for {worst_gap_ms} ms"
        );
        assert!(
            log.entries()[last..]
                .iter()
                .all(|entry| entry.context == ExecContext::OffWorker),
            "the perf rebuild must run off the worker pool"
        );
        assert_eq!(perf_index.len(), 512);
        assert!(perf_index.label_names().contains(&"region"));
        assert_eq!(perf_index.label_values("region"), vec!["kur", "msk", "scl"]);
        assert_eq!(gauge.get(), perf_index.bytes());
        assert!(gauge.get() > built.bytes(), "a bigger part set is bigger");

        // A second rebuild is byte-identical (deterministic, not drifting).
        let again = rebuild_index_offloaded(&log, perf, None).await.unwrap();
        assert_eq!(again.encode(), perf_index.encode());
    }

    /// The label cardinality of `ts-perf-v1`: 512 series, five labels each.
    fn perf_shaped_series() -> Vec<(u64, Labels)> {
        let regions = ["msk", "scl", "kur"];
        (0..512)
            .map(|index| {
                let set = labels(&[
                    ("__name__", "ts_perf_value"),
                    ("job", "ts-perf"),
                    ("instance", &format!("instance-{:03}", index % 8)),
                    ("region", regions[index % regions.len()]),
                    ("host", &format!("host-{index:03}")),
                ]);
                (crate::series_id::series_id(&set), set)
            })
            .collect()
    }

    #[test]
    fn an_index_over_an_empty_part_is_empty_not_a_failure() {
        let index = LabelIndex::insert_all(Vec::new()).unwrap();
        assert!(index.is_empty());
        assert_eq!(index.len(), 0);
        assert_eq!(index.postings_count(), 0);
        assert!(index.label_names().is_empty());
        assert!(!index.has_label("__name__"));
        assert_eq!(index.universe().len(), 0);
        assert_eq!(index.bytes(), LabelIndex::new().bytes());
        assert_eq!(index, LabelIndex::new());
        assert_eq!(
            Arc::new(index).encode(),
            LabelIndex::default().encode(),
            "an empty index is still encodable"
        );
    }
}
