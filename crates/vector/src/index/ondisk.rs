//! On-disk / mmap / chunked index variant (020 T094; FR-042/FR-121; research R26).
//!
//! The index is written to its own sidecar file (magic + version + dimension +
//! count + `(id, vector)` records) and searched through a **memory map**
//! (`memmap2`) in fixed-size **chunks**, so it never has to be resident on the
//! heap. It is selected by the `on_disk` config flag; a missing, truncated, or
//! otherwise unsuitable sidecar is refused and the engine degrades to the exact
//! path (FR-042).

use crate::error::VectorError;
use crate::index::{order_scored, IndexEntry, VectorIndex};
use crate::metric::score;
use crate::model::named_vector::IndexKind;
use memmap2::Mmap;
use spacestorage_types::VectorMetric;
use std::fs::File;
use std::io::{BufWriter, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;

/// Magic + format version + header size for the on-disk sidecar.
const ONDISK_MAGIC: &[u8; 8] = b"SSVECIDX";
const ONDISK_FORMAT_VERSION: u32 = 1;
const HEADER_LEN: usize = 8 + 4 + 4 + 8;
/// Records are scanned this many at a time (the "chunked" variant).
const CHUNK: usize = 512;

static NEXT_TEMP: AtomicU64 = AtomicU64::new(0);

/// Owns the mapped file; removes it on drop when the index created it.
struct OnDiskBacking {
    path: PathBuf,
    mmap: Mmap,
    remove_on_drop: bool,
}

impl Drop for OnDiskBacking {
    fn drop(&mut self) {
        if self.remove_on_drop {
            let _ = std::fs::remove_file(&self.path);
        }
    }
}

/// An on-disk, mmap-backed, chunk-scanned variant of the exact index (FR-042).
#[derive(Clone)]
pub struct OnDiskIndex {
    backing: Arc<OnDiskBacking>,
    metric: VectorMetric,
    dim: usize,
    count: usize,
    offsets: Arc<Vec<usize>>,
}

impl std::fmt::Debug for OnDiskIndex {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("OnDiskIndex")
            .field("path", &self.backing.path)
            .field("metric", &self.metric)
            .field("dim", &self.dim)
            .field("count", &self.count)
            .finish_non_exhaustive()
    }
}

impl OnDiskIndex {
    /// Write `entries` to a fresh temp sidecar and mmap it (FR-042/FR-121).
    pub fn build(entries: Vec<IndexEntry>, metric: VectorMetric) -> Result<Self, VectorError> {
        let path = unique_temp_path();
        write_entries(&path, &entries)?;
        Self::map(&path, metric, true)
    }

    /// Write `entries` to a caller-chosen, **stable** sidecar path and mmap it.
    /// Used for persisted segments (FR-121/T140): the file survives a restart and
    /// is reopened with [`OnDiskIndex::open`] through a memory map.
    pub fn build_at(
        path: &Path,
        entries: Vec<IndexEntry>,
        metric: VectorMetric,
    ) -> Result<Self, VectorError> {
        write_entries(path, &entries)?;
        Self::map(path, metric, false)
    }

    /// Open an existing on-disk sidecar. A missing or malformed file is refused
    /// (unsuitable) so the caller can fall back to exact (FR-042).
    pub fn open(path: &Path, metric: VectorMetric) -> Result<Self, VectorError> {
        Self::map(path, metric, false)
    }

    fn map(path: &Path, metric: VectorMetric, remove_on_drop: bool) -> Result<Self, VectorError> {
        let file = File::open(path).map_err(|e| VectorError::InvalidParameter {
            parameter: "index",
            detail: format!("on-disk index {} is unusable: {e}", path.display()),
        })?;
        // SAFETY: the mapping is only read; the file is not modified while mapped.
        let mmap = unsafe { Mmap::map(&file).map_err(map_io_error)? };
        if mmap.len() < HEADER_LEN || &mmap[0..8] != ONDISK_MAGIC {
            return Err(VectorError::InvalidParameter {
                parameter: "index",
                detail: "on-disk index has a bad header".into(),
            });
        }
        let version = u32::from_le_bytes(mmap[8..12].try_into().unwrap());
        if version != ONDISK_FORMAT_VERSION {
            return Err(VectorError::InvalidParameter {
                parameter: "index",
                detail: format!("on-disk index version {version} unsupported"),
            });
        }
        let dim = u32::from_le_bytes(mmap[12..16].try_into().unwrap()) as usize;
        let count = u64::from_le_bytes(mmap[16..24].try_into().unwrap()) as usize;
        let mut offsets = Vec::with_capacity(count);
        let mut cursor = HEADER_LEN;
        for _ in 0..count {
            if cursor + 4 > mmap.len() {
                return Err(truncated());
            }
            offsets.push(cursor);
            let id_len = u32::from_le_bytes(mmap[cursor..cursor + 4].try_into().unwrap()) as usize;
            cursor += 4 + id_len + dim * 4;
            if cursor > mmap.len() {
                return Err(truncated());
            }
        }
        Ok(Self {
            backing: Arc::new(OnDiskBacking {
                path: path.to_path_buf(),
                mmap,
                remove_on_drop,
            }),
            metric,
            dim,
            count,
            offsets: Arc::new(offsets),
        })
    }

    /// The sidecar path.
    pub fn path(&self) -> &Path {
        &self.backing.path
    }

    /// Number of records.
    pub fn len(&self) -> usize {
        self.count
    }

    /// Whether the index holds no records.
    pub fn is_empty(&self) -> bool {
        self.count == 0
    }

    /// The indexed dimension.
    pub fn dim(&self) -> usize {
        self.dim
    }

    /// Size of the mapped sidecar in bytes.
    pub fn file_bytes(&self) -> usize {
        self.backing.mmap.len()
    }

    /// The variant is chunk-scanned from the mapping.
    pub fn is_chunked(&self) -> bool {
        true
    }

    /// Score the record at the stored offset without materializing the whole set.
    fn score_at(&self, offset: usize, query: &[f32]) -> (String, f32) {
        let mmap = &self.backing.mmap;
        let id_len = u32::from_le_bytes(mmap[offset..offset + 4].try_into().unwrap()) as usize;
        let id_start = offset + 4;
        let id = String::from_utf8_lossy(&mmap[id_start..id_start + id_len]).into_owned();
        let base = id_start + id_len;
        let mut vector = Vec::with_capacity(self.dim);
        for d in 0..self.dim {
            let at = base + d * 4;
            vector.push(f32::from_le_bytes(mmap[at..at + 4].try_into().unwrap()));
        }
        (id, score(self.metric, &vector, query))
    }
}

impl VectorIndex for OnDiskIndex {
    fn kind(&self) -> IndexKind {
        // `on_disk` is a storage variant of the exact primitive, not a separate
        // index kind (data-model: `plain|hnsw|sparse|kdtree|scann (+ on_disk)`).
        IndexKind::Plain
    }

    fn metric(&self) -> VectorMetric {
        self.metric
    }

    fn len(&self) -> usize {
        self.count
    }

    fn search(&self, query: &[f32], k: usize) -> Vec<(String, f32)> {
        if k == 0 || self.count == 0 {
            return Vec::new();
        }
        let mut scored: Vec<(String, f32)> = Vec::with_capacity(self.count);
        for chunk in self.offsets.chunks(CHUNK) {
            for &offset in chunk {
                scored.push(self.score_at(offset, query));
            }
        }
        order_scored(&mut scored, self.metric);
        scored.truncate(k);
        scored
    }
}

fn unique_temp_path() -> PathBuf {
    let n = NEXT_TEMP.fetch_add(1, Ordering::Relaxed);
    std::env::temp_dir().join(format!(
        "spacestorage-vector-{}-{n}.idx",
        std::process::id()
    ))
}

/// Write an on-disk sidecar at `path` (header + `(id, vector)` records), fsynced.
fn write_entries(path: &Path, entries: &[IndexEntry]) -> Result<(), VectorError> {
    let dim = entries.first().map(|e| e.vector.len()).unwrap_or(0);
    let file = File::create(path).map_err(map_io_error)?;
    let mut writer = BufWriter::new(file);
    write_all(&mut writer, ONDISK_MAGIC)?;
    write_all(&mut writer, &ONDISK_FORMAT_VERSION.to_le_bytes())?;
    write_all(&mut writer, &(dim as u32).to_le_bytes())?;
    write_all(&mut writer, &(entries.len() as u64).to_le_bytes())?;
    for entry in entries {
        let id = entry.id.as_bytes();
        write_all(&mut writer, &(id.len() as u32).to_le_bytes())?;
        write_all(&mut writer, id)?;
        for value in &entry.vector {
            write_all(&mut writer, &value.to_le_bytes())?;
        }
    }
    writer.flush().map_err(map_io_error)?;
    writer
        .into_inner()
        .map_err(|e| map_io_error(e.into_error()))?
        .sync_all()
        .map_err(map_io_error)?;
    Ok(())
}

fn write_all(writer: &mut BufWriter<File>, bytes: &[u8]) -> Result<(), VectorError> {
    writer.write_all(bytes).map_err(map_io_error)
}

fn map_io_error(e: std::io::Error) -> VectorError {
    VectorError::Internal {
        detail: format!("on-disk index io: {e}"),
    }
}

fn truncated() -> VectorError {
    VectorError::InvalidParameter {
        parameter: "index",
        detail: "on-disk index is truncated".into(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::index::plain::brute_force_topk;

    fn fixture(n: usize, dim: usize) -> Vec<IndexEntry> {
        (0..n)
            .map(|i| IndexEntry {
                id: format!("p{i:02}"),
                vector: (0..dim)
                    .map(|d| (((i * 7 + d * 3) % 23) as f32) / 23.0)
                    .collect(),
            })
            .collect()
    }

    /// T089 (FR-042/FR-121): the on-disk/mmap/chunked variant is searchable and
    /// matches the exact path.
    #[test]
    fn on_disk_variant_is_searchable_and_matches_exact() {
        let entries = fixture(120, 4);
        let index = OnDiskIndex::build(entries.clone(), VectorMetric::Euclid).unwrap();
        assert_eq!(index.kind(), IndexKind::Plain);
        assert_eq!(index.len(), 120);
        assert_eq!(index.dim(), 4);
        assert!(index.file_bytes() >= HEADER_LEN);
        assert!(index.is_chunked());
        assert!(index.path().exists());

        let query = [0.4f32, 0.1, 0.9, 0.3];
        let got: Vec<String> = index.search(&query, 5).into_iter().map(|(id, _)| id).collect();
        let truth = brute_force_topk(&entries, &query, VectorMetric::Euclid, 5)
            .into_iter()
            .map(|(id, _)| id)
            .collect::<Vec<_>>();
        assert_eq!(got, truth);
    }

    /// T089 (FR-042/FR-121): a sidecar can be reopened from its path, and a
    /// missing/unsuitable index is refused so the caller degrades to exact.
    #[test]
    fn reopen_round_trips_and_a_missing_index_is_refused() {
        let entries = fixture(20, 3);
        let index = OnDiskIndex::build(entries.clone(), VectorMetric::Cosine).unwrap();
        let path = index.path().to_path_buf();
        let reopened = OnDiskIndex::open(&path, VectorMetric::Cosine).unwrap();
        let query = [0.5f32, 0.5, 0.1];
        let a: Vec<String> = index.search(&query, 3).into_iter().map(|(id, _)| id).collect();
        let b: Vec<String> = reopened.search(&query, 3).into_iter().map(|(id, _)| id).collect();
        assert_eq!(a, b);

        let missing = std::env::temp_dir().join("spacestorage-vector-never-exists.idx");
        let _ = std::fs::remove_file(&missing);
        let err = OnDiskIndex::open(&missing, VectorMetric::Cosine).unwrap_err();
        assert!(matches!(err, VectorError::InvalidParameter { parameter: "index", .. }));
    }
}
