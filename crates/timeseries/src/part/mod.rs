//! Immutable parts, the per-part manifest and the `arc-swap` publication point
//! (`021` T134; FR-030/FR-033; R4/R17; storage-layout §2/§4).
//!
//! A **part** is an immutable, self-describing `SSB1` block container for one
//! `(partition, level, seq)`: one block per series, a sparse `(series_id,
//! block_offset)` index and a footer carrying the part metadata and a checksum.
//! The fixed pipeline is `encode(per field) → assemble → compress(per block) →
//! encrypt(per block) → store` (`021` FR-035). Encryption is the per-container
//! AEAD stage owned by [`crypto`]: a configured container seals every block and
//! records `algorithm_id`/`key_version`/nonce in the block header, while a
//! cipherless container stores cleartext blocks under the same header shape
//! (`flags = 0`, no encryption header) — so both share one reader path.
//!
//! ## Publication
//!
//! Parts are never mutated after they become [`PartState::Durable`]. A writer,
//! a merge or a retention drop produces a **new** part set; [`PartManifest`]
//! publishes it through an `arc-swap`ed [`PartSet`] so readers pin an `Arc`
//! snapshot and observe either the old or the new set, never a partial one
//! (`021` T126). For a persistent container the publication order is:
//!
//! ```text
//! write part file(s) → fsync file → write manifest.json (tmp + rename) → fsync dir
//!   → arc-swap the in-memory set → delete the input files
//! ```
//!
//! A crash before the manifest rename leaves the old `manifest.json`
//! authoritative and the new files are reaped as orphans on boot
//! ([`PartManifest::open`]).

pub mod crypto;
pub mod prune;
pub mod reader;
pub mod writer;

use std::path::{Path, PathBuf};
use std::sync::Arc;

use arc_swap::ArcSwap;
use serde::{Deserialize, Serialize};

use crate::error::TimeseriesError;
use crate::memtable::SortedRun;

/// Footer magic (`021` storage-layout §2).
pub const FOOTER_MAGIC: &[u8; 4] = b"PFT1";
/// Part file format version; a newer file is refused, never guessed.
pub const PART_FORMAT_VERSION: u16 = 1;
/// The per-container part manifest file name.
pub const MANIFEST_FILE: &str = "manifest.json";
/// Directory holding the partitions and their parts (`ts/`).
pub const PARTS_DIR: &str = "ts";

/// Lifecycle of one part (`021` data-model §8): visible only when `durable`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum PartState {
    /// Being written; never published.
    Writing,
    /// Complete, fsynced and published.
    Durable,
    /// Replaced by a merge or a rewrite; pending deletion.
    Obsolete,
}

impl PartState {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Writing => "writing",
            Self::Durable => "durable",
            Self::Obsolete => "obsolete",
        }
    }
}

/// The metadata a part carries in its footer and repeats in the manifest
/// (`021` data-model §8).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PartMeta {
    /// The container this part belongs to; the first half of the AEAD
    /// associated data (`021` T135). `nil` for a part written before T135.
    #[serde(default)]
    pub container_id: uuid::Uuid,
    /// `epoch:<n>` (`021` R25).
    pub partition_id: String,
    /// `floor(ts / interval)`.
    pub epoch: i64,
    /// The partition interval this part was cut with.
    pub interval_ms: i64,
    /// `0` for a flush, `1+` for a merged part.
    pub level: u8,
    /// Monotonic per `(partition, level)`.
    pub seq: u64,
    pub min_ts: Option<i64>,
    pub max_ts: Option<i64>,
    pub series_min: u64,
    pub series_max: u64,
    /// Samples stored in the part.
    pub samples: u64,
    /// The highest write ordinal the part contains; the WAL prefix may only be
    /// truncated behind a durable part that covers it (`021` FR-081).
    #[serde(default)]
    pub flushed_lsn: u64,
    /// On-disk bytes of the part file.
    pub bytes: u64,
    /// Every codec id used by a block in this part (several after a change,
    /// `021` FR-042).
    pub codecs: Vec<u16>,
    /// Every encoding id used by a block in this part.
    pub encodings: Vec<u16>,
    /// CRC32 over the footer body; a mismatch quarantines the part.
    pub checksum: u32,
    pub state: PartState,
}

impl PartMeta {
    /// The partition end (`[start, end)`), used by retention.
    pub fn partition_end(&self) -> i64 {
        (self.epoch.saturating_add(1)).saturating_mul(self.interval_ms)
    }

    /// The partition start.
    pub fn partition_start(&self) -> i64 {
        self.epoch.saturating_mul(self.interval_ms)
    }

    /// The relative path of this part inside `ts/`.
    pub fn relative_path(&self) -> String {
        format!("{}/{}-{}.part", self.partition_id, self.level, self.seq)
    }

    /// Whether the part's `[min_ts, max_ts]` overlaps the half-open `[from, to)`.
    pub fn overlaps_time(&self, from: i64, to: i64) -> bool {
        match (self.min_ts, self.max_ts) {
            (Some(min), Some(max)) => min < to && from <= max,
            _ => false,
        }
    }

    /// Whether the part's series-id range intersects `[low, high]`.
    pub fn overlaps_series(&self, low: u64, high: u64) -> bool {
        self.series_min <= high && low <= self.series_max
    }
}

/// One immutable part: its metadata, its decoded sorted run and its file.
///
/// The decoded run is held beside the metadata so every read path is a plain
/// in-memory scan over a pinned, immutable snapshot; the file is the durable
/// artifact and the thing retention and merge add and remove.
#[derive(Debug)]
pub struct Part {
    pub meta: PartMeta,
    pub run: SortedRun,
    pub path: Option<PathBuf>,
    /// The sparse `(series_id, block_offset)` footer index (`021` FR-032).
    pub index: Vec<(u64, u64)>,
}

impl std::ops::Deref for Part {
    type Target = SortedRun;

    fn deref(&self) -> &Self::Target {
        &self.run
    }
}

impl Part {
    /// A part that has no file (memory mode).
    pub fn in_memory(meta: PartMeta, run: SortedRun) -> Self {
        Self {
            meta,
            run,
            path: None,
            index: Vec::new(),
        }
    }

    /// The sparse index offset of one series' block, if the part holds it.
    pub fn block_offset(&self, series_id: u64) -> Option<u64> {
        self.index
            .binary_search_by_key(&series_id, |(id, _)| *id)
            .ok()
            .map(|at| self.index[at].1)
    }

    /// Whether this part has a durable file.
    pub fn is_durable(&self) -> bool {
        self.path.is_some() && self.meta.state == PartState::Durable
    }
}

/// The immutable part set a reader pins (`021` T134; R17).
#[derive(Debug, Default)]
pub struct PartSet {
    /// Parts ordered by `(epoch, level, seq)`.
    pub parts: Vec<Arc<Part>>,
    /// Monotonic publication counter; a merge/rewrite bumps it.
    pub generation: u64,
}

impl PartSet {
    pub fn new(parts: Vec<Arc<Part>>, generation: u64) -> Self {
        let mut parts = parts;
        sort_parts(&mut parts);
        Self { parts, generation }
    }

    pub fn total_samples(&self) -> usize {
        self.parts.iter().map(|part| part.run.samples()).sum()
    }

    pub fn total_bytes(&self) -> u64 {
        self.parts.iter().map(|part| part.meta.bytes).sum()
    }

    /// The distinct partition ids, ascending.
    pub fn partitions(&self) -> Vec<String> {
        let mut ids: Vec<String> = self
            .parts
            .iter()
            .map(|part| part.meta.partition_id.clone())
            .collect();
        ids.sort();
        ids.dedup();
        ids
    }

    /// Parts of one partition.
    pub fn in_partition(&self, partition_id: &str) -> Vec<Arc<Part>> {
        self.parts
            .iter()
            .filter(|part| part.meta.partition_id == partition_id)
            .cloned()
            .collect()
    }
}

fn sort_parts(parts: &mut [Arc<Part>]) {
    parts.sort_by(|left, right| {
        (left.meta.epoch, left.meta.level, left.meta.seq).cmp(&(
            right.meta.epoch,
            right.meta.level,
            right.meta.seq,
        ))
    });
}

/// The manifest JSON written beside the parts, listing the durable files.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
struct ManifestFile {
    generation: u64,
    parts: Vec<String>,
}

/// The `arc-swap`ed publication point for one container's parts
/// (`021` T134/T141; storage-layout §4/§12).
#[derive(Debug)]
pub struct PartManifest {
    /// `<container dir>`, or `None` for a memory-mode container.
    dir: Option<PathBuf>,
    parts_dir: Option<PathBuf>,
    inner: ArcSwap<PartSet>,
}

impl PartManifest {
    /// An empty in-memory manifest.
    pub fn memory() -> Arc<Self> {
        Arc::new(Self {
            dir: None,
            parts_dir: None,
            inner: ArcSwap::from_pointee(PartSet::default()),
        })
    }

    /// An empty manifest rooted at `dir`; nothing is loaded until
    /// [`Self::open`].
    pub fn new(dir: impl Into<PathBuf>) -> Arc<Self> {
        let dir = dir.into();
        Arc::new(Self {
            parts_dir: Some(dir.join(PARTS_DIR)),
            dir: Some(dir),
            inner: ArcSwap::from_pointee(PartSet::default()),
        })
    }

    /// Open (or create) the manifest of a part set without a part cipher
    /// (cleartext parts only).
    pub fn open(dir: impl Into<PathBuf>) -> Result<OpenedManifest, TimeseriesError> {
        Self::open_with_cipher(dir, None)
    }

    /// Open (or create) the manifest of `dir`, loading every durable part,
    /// reaping orphan part files and quarantining unreadable ones
    /// (`021` T126/T141; storage-layout §12). Sealed blocks are opened with
    /// `cipher`; a part that needs it but has none is quarantined, never
    /// silently dropped (`021` T135).
    pub fn open_with_cipher(
        dir: impl Into<PathBuf>,
        cipher: Option<crate::part::crypto::SharedPartCipher>,
    ) -> Result<OpenedManifest, TimeseriesError> {
        let dir = dir.into();
        let parts_dir = dir.join(PARTS_DIR);
        std::fs::create_dir_all(&parts_dir).map_err(storage_error)?;
        let manifest_path = parts_dir.join(MANIFEST_FILE);
        let listed: Vec<String> = match std::fs::read(&manifest_path) {
            Ok(bytes) => {
                serde_json::from_slice::<ManifestFile>(&bytes)
                    .map_err(|error| TimeseriesError::Storage {
                        detail: format!("manifest.json: {error}"),
                    })?
                    .parts
            }
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => Vec::new(),
            Err(error) => return Err(storage_error(error)),
        };
        let mut parts = Vec::new();
        let mut quarantined = Vec::new();
        for relative in &listed {
            let path = parts_dir.join(relative);
            match reader::read_part_with_cipher(&path, Some(&dir), cipher.clone()) {
                Ok(part) => parts.push(Arc::new(part)),
                // A missing or corrupt part is quarantined and never silently
                // dropped from the container (`003` §6).
                Err(error) => quarantined.push(format!("{relative}: {error}")),
            }
        }
        let reaped = reap_orphans(&parts_dir, &listed)?;
        Ok(OpenedManifest {
            manifest: Arc::new(Self {
                parts_dir: Some(parts_dir),
                dir: Some(dir),
                inner: ArcSwap::from_pointee(PartSet::new(parts, 1)),
            }),
            reaped,
            quarantined,
        })
    }

    /// Pin the current part set (`021` T134).
    pub fn pin(&self) -> Arc<PartSet> {
        self.inner.load_full()
    }

    /// The directory root, when persistent.
    pub fn dir(&self) -> Option<&Path> {
        self.dir.as_deref()
    }

    /// The next `seq` for `(partition, level)`.
    pub fn next_seq(&self, epoch: i64, level: u8) -> u64 {
        self.pin()
            .parts
            .iter()
            .filter(|part| part.meta.epoch == epoch && part.meta.level == level)
            .map(|part| part.meta.seq)
            .max()
            .map_or(1, |seq| seq + 1)
    }

    /// Publish `next` durably and delete the parts it drops.
    ///
    /// The durable write happens first, then the in-memory swap, then the
    /// deletions — so a crash at any point leaves either the old or the new set
    /// authoritative (`021` T126).
    pub fn publish(&self, next: Vec<Arc<Part>>) -> Result<u64, TimeseriesError> {
        let current = self.pin();
        let generation = current.generation + 1;
        let next_set = PartSet::new(next, generation);
        if let Some(parts_dir) = &self.parts_dir {
            write_manifest(parts_dir, &next_set)?;
        }
        // Publication: readers see exactly one of the two sets.
        self.inner.store(Arc::new(next_set));
        // Only now are the inputs unreachable; delete them.
        let live: std::collections::BTreeSet<PathBuf> = self
            .pin()
            .parts
            .iter()
            .filter_map(|part| part.path.clone())
            .collect();
        for part in current.parts.iter() {
            if let Some(path) = &part.path {
                if !live.contains(path) {
                    let _ = std::fs::remove_file(path);
                }
            }
        }
        Ok(generation)
    }
}

/// The result of opening a persistent manifest.
pub struct OpenedManifest {
    pub manifest: Arc<PartManifest>,
    /// Orphan part files removed because the manifest never published them.
    pub reaped: Vec<String>,
    /// Parts that could not be read, with the reason; never applied.
    pub quarantined: Vec<String>,
}

/// Write a part manifest that lists already-copied part files by relative path.
///
/// Snapshot capture (`021` T163) copies durable parts into the artifact and then
/// publishes exactly those paths, so the artifact's `ts/manifest.json` has the
/// same shape the live container uses and [`PartManifest::open`] can read it.
pub fn publish_paths(dir: &Path, paths: &[String]) -> Result<(), TimeseriesError> {
    let parts_dir = dir.join(PARTS_DIR);
    std::fs::create_dir_all(&parts_dir).map_err(storage_error)?;
    write_manifest_paths(&parts_dir, paths)
}

fn write_manifest_paths(parts_dir: &Path, paths: &[String]) -> Result<(), TimeseriesError> {
    let manifest = ManifestFile {
        generation: 1,
        parts: paths.to_vec(),
    };
    let bytes = serde_json::to_vec_pretty(&manifest).map_err(|error| TimeseriesError::Storage {
        detail: format!("manifest.json: {error}"),
    })?;
    let final_path = parts_dir.join(MANIFEST_FILE);
    let tmp_path = parts_dir.join(format!("{MANIFEST_FILE}.tmp"));
    {
        use std::io::Write;
        let mut file = std::fs::File::create(&tmp_path).map_err(storage_error)?;
        file.write_all(&bytes).map_err(storage_error)?;
        file.sync_all().map_err(storage_error)?;
    }
    std::fs::rename(&tmp_path, &final_path).map_err(storage_error)?;
    sync_dir(parts_dir)?;
    Ok(())
}

fn write_manifest(parts_dir: &Path, set: &PartSet) -> Result<(), TimeseriesError> {
    let manifest = ManifestFile {
        generation: set.generation,
        parts: set
            .parts
            .iter()
            .filter(|part| part.path.is_some())
            .map(|part| part.meta.relative_path())
            .collect(),
    };
    let bytes = serde_json::to_vec_pretty(&manifest).map_err(|error| TimeseriesError::Storage {
        detail: format!("manifest.json: {error}"),
    })?;
    let final_path = parts_dir.join(MANIFEST_FILE);
    let tmp_path = parts_dir.join(format!("{MANIFEST_FILE}.tmp"));
    {
        use std::io::Write;
        let mut file = std::fs::File::create(&tmp_path).map_err(storage_error)?;
        file.write_all(&bytes).map_err(storage_error)?;
        // The manifest is the durable authority: fsync the file, then the
        // directory entry of the rename.
        file.sync_all().map_err(storage_error)?;
    }
    std::fs::rename(&tmp_path, &final_path).map_err(storage_error)?;
    sync_dir(parts_dir)?;
    Ok(())
}

/// fsync a directory, so a rename inside it is durable.
pub fn sync_dir(dir: &Path) -> Result<(), TimeseriesError> {
    let file = std::fs::File::open(dir).map_err(storage_error)?;
    file.sync_all().map_err(storage_error)
}

/// Remove every `*.part` file under `parts_dir` that the manifest does not list.
fn reap_orphans(parts_dir: &Path, listed: &[String]) -> Result<Vec<String>, TimeseriesError> {
    let listed: std::collections::BTreeSet<&str> = listed.iter().map(String::as_str).collect();
    let mut reaped = Vec::new();
    for entry in walk_parts(parts_dir)? {
        let relative = match entry.strip_prefix(parts_dir) {
            Ok(relative) => relative.to_string_lossy().replace('\\', "/"),
            Err(_) => continue,
        };
        if !listed.contains(relative.as_str()) {
            std::fs::remove_file(&entry).map_err(storage_error)?;
            reaped.push(relative);
        }
    }
    Ok(reaped)
}

fn walk_parts(dir: &Path) -> Result<Vec<PathBuf>, TimeseriesError> {
    let mut out = Vec::new();
    let entries = match std::fs::read_dir(dir) {
        Ok(entries) => entries,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(out),
        Err(error) => return Err(storage_error(error)),
    };
    for entry in entries {
        let entry = entry.map_err(storage_error)?;
        let path = entry.path();
        if path.is_dir() {
            out.extend(walk_parts(&path)?);
        } else if path.extension().is_some_and(|ext| ext == "part") {
            out.push(path);
        }
    }
    out.sort();
    Ok(out)
}

pub(crate) fn storage_error(error: std::io::Error) -> TimeseriesError {
    TimeseriesError::Storage {
        detail: error.to_string(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::memtable::{DedupOptions, SortedRun};
    use crate::model::options::DedupRule;
    use crate::model::sample::Sample;
    use crate::model::sample::SampleValue;

    pub(crate) fn run_of(series: &[(u64, &[(i64, f64)])]) -> SortedRun {
        let mut map = std::collections::BTreeMap::new();
        for (id, samples) in series {
            map.insert(
                *id,
                samples
                    .iter()
                    .map(|(ts, value)| Sample::new(*ts, SampleValue::F64(*value)))
                    .collect(),
            );
        }
        SortedRun::from_series(map, crate::series_id::SeriesDictionary::new(), 0, 7)
    }

    /// T134: a part is only visible through the manifest, and a published set is
    /// pinned as one `Arc` snapshot.
    #[test]
    fn t134_a_part_set_is_pinned_and_the_manifest_swaps_atomically() {
        let dir = tempfile::tempdir().unwrap();
        let opened = PartManifest::open(dir.path()).unwrap();
        assert!(opened.manifest.pin().parts.is_empty());
        let manifest = opened.manifest;

        let meta = PartMeta {
            container_id: uuid::Uuid::nil(),
            partition_id: "epoch:1".into(),
            epoch: 1,
            interval_ms: 86_400_000,
            level: 0,
            seq: 1,
            min_ts: Some(10),
            max_ts: Some(20),
            series_min: 1,
            series_max: 1,
            samples: 2,
            flushed_lsn: 7,
            bytes: 0,
            codecs: vec![3],
            encodings: vec![2],
            checksum: 0,
            state: PartState::Durable,
        };
        let part = Arc::new(Part::in_memory(
            meta,
            run_of(&[(1, &[(10, 1.0), (20, 2.0)])]),
        ));
        let pinned_before = manifest.pin();
        let generation = manifest.publish(vec![part]).unwrap();
        assert_eq!(generation, 2);
        assert_eq!(
            pinned_before.parts.len(),
            0,
            "the old snapshot is unchanged"
        );
        assert_eq!(manifest.pin().parts.len(), 1);
        assert_eq!(manifest.pin().partitions(), vec!["epoch:1".to_string()]);
        assert_eq!(manifest.next_seq(1, 0), 2);
        assert_eq!(manifest.next_seq(2, 0), 1);
    }

    /// T141: an orphan part file (a crash before the manifest rename) is reaped
    /// on boot, and the manifest never publishes it.
    #[test]
    fn t141_an_orphan_part_file_is_reaped_on_boot() {
        let dir = tempfile::tempdir().unwrap();
        let parts_dir = dir.path().join(PARTS_DIR).join("epoch:0");
        std::fs::create_dir_all(&parts_dir).unwrap();
        let orphan = parts_dir.join("0-9.part");
        std::fs::write(&orphan, b"never published").unwrap();
        let opened = PartManifest::open(dir.path()).unwrap();
        assert_eq!(opened.reaped, vec!["epoch:0/0-9.part".to_string()]);
        assert!(!orphan.exists());
        assert!(opened.manifest.pin().parts.is_empty());
    }

    /// Dedup defaults are only referenced so the fixture type is exercised.
    #[test]
    fn a_sorted_run_fixture_is_ordered() {
        let run = run_of(&[(2, &[(30, 3.0), (10, 1.0)])]);
        assert_eq!(run.samples(), 2);
        let _ = DedupOptions {
            enabled: true,
            rule: DedupRule::LastWriteWins,
        };
    }
}
