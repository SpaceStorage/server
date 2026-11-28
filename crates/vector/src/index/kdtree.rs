//! `kiddo`-backed KD-tree ANN primitive (020 T092; FR-043; research R5).
//!
//! The KD-tree structure itself is `kiddo`'s (the `003` R20 choice); this module
//! owns the engine seam: the Euclidean-only, low-dimensional contract, the
//! brute-force-consistent top-k, and **our own serialization** (the raw
//! `(id, vector)` records — `kiddo`'s own on-disk form is deliberately not used,
//! so the index sidecar passes through the `003` block pipeline, R26).
//!
//! A KD-tree answers **exact** nearest neighbours for the low dimensions it is
//! designed for; a dimension or metric the structure cannot represent is
//! unsuitable and the engine degrades to the exact path (FR-042).

use crate::error::VectorError;
use crate::index::{order_scored, IndexEntry, VectorIndex};
use crate::metric::score;
use crate::model::named_vector::IndexKind;
use kiddo::{ImmutableKdTree, SquaredEuclidean};
use spacestorage_types::VectorMetric;
use std::num::NonZeroUsize;
use std::sync::Arc;

/// Magic + format version for the KD-tree sidecar serialization.
const KD_MAGIC: &[u8; 8] = b"SSKDTREE";
const KD_FORMAT_VERSION: u32 = 1;

/// A `kiddo`-backed KD-tree over 2- or 3-dimensional Euclidean vectors (FR-043).
#[derive(Debug, Clone)]
pub struct KdTreeIndex {
    entries: Vec<IndexEntry>,
    dim: usize,
    metric: VectorMetric,
    tree2: Option<Arc<ImmutableKdTree<f32, 2>>>,
    tree3: Option<Arc<ImmutableKdTree<f32, 3>>>,
}

impl KdTreeIndex {
    /// Build the KD-tree. Only the `euclid` metric and 2-/3-dimensional vectors
    /// are representable; any other input is **unsuitable** and refused so the
    /// caller can fall back to exact (FR-042).
    pub fn build(entries: Vec<IndexEntry>, metric: VectorMetric) -> Result<Self, VectorError> {
        if metric != VectorMetric::Euclid {
            return Err(VectorError::InvalidParameter {
                parameter: "index",
                detail: "kd_tree supports the euclid metric only".into(),
            });
        }
        let dim = entries.first().map(|e| e.vector.len()).unwrap_or(0);
        if entries.iter().any(|e| e.vector.len() != dim) {
            return Err(VectorError::InvalidParameter {
                parameter: "dimension",
                detail: "kd_tree entries must all share one dimension".into(),
            });
        }
        if entries.is_empty() {
            return Ok(Self {
                entries,
                dim,
                metric,
                tree2: None,
                tree3: None,
            });
        }
        match dim {
            2 => {
                let points: Vec<[f32; 2]> =
                    entries.iter().map(|e| [e.vector[0], e.vector[1]]).collect();
                let tree = ImmutableKdTree::<f32, 2>::new_from_slice(&points)
                    .map_err(kd_construction_error)?;
                Ok(Self {
                    entries,
                    dim,
                    metric,
                    tree2: Some(Arc::new(tree)),
                    tree3: None,
                })
            }
            3 => {
                let points: Vec<[f32; 3]> = entries
                    .iter()
                    .map(|e| [e.vector[0], e.vector[1], e.vector[2]])
                    .collect();
                let tree = ImmutableKdTree::<f32, 3>::new_from_slice(&points)
                    .map_err(kd_construction_error)?;
                Ok(Self {
                    entries,
                    dim,
                    metric,
                    tree2: None,
                    tree3: Some(Arc::new(tree)),
                })
            }
            other => Err(VectorError::InvalidParameter {
                parameter: "dimension",
                detail: format!("kd_tree supports 2- and 3-dimensional vectors, got {other}"),
            }),
        }
    }

    /// The dimensionalities this KD-tree can represent.
    pub fn supported_dims() -> &'static [usize] {
        &[2, 3]
    }

    /// The indexed dimension (0 when the index is empty).
    pub fn dim(&self) -> usize {
        self.dim
    }

    /// The metric (always `euclid` for a KD-tree).
    pub fn metric(&self) -> VectorMetric {
        self.metric
    }

    /// Our own serialization of the KD-tree sidecar (FR-043; R26): magic,
    /// version, dimension, count, then the raw `(id, vector)` records. The
    /// `kiddo` tree is rebuilt from the records on load — no foreign format.
    pub fn to_bytes(&self) -> Vec<u8> {
        let mut out = Vec::with_capacity(24 + self.entries.len() * (self.dim * 4 + 16));
        out.extend_from_slice(KD_MAGIC);
        out.extend_from_slice(&KD_FORMAT_VERSION.to_le_bytes());
        out.extend_from_slice(&(self.dim as u32).to_le_bytes());
        out.extend_from_slice(&(self.entries.len() as u64).to_le_bytes());
        for entry in &self.entries {
            let id = entry.id.as_bytes();
            out.extend_from_slice(&(id.len() as u32).to_le_bytes());
            out.extend_from_slice(id);
            for value in &entry.vector {
                out.extend_from_slice(&value.to_le_bytes());
            }
        }
        out
    }

    /// Reconstruct the KD-tree from [`KdTreeIndex::to_bytes`] output.
    pub fn from_bytes(bytes: &[u8], metric: VectorMetric) -> Result<Self, VectorError> {
        let mut cursor = 0usize;
        let header = bytes.get(cursor..cursor + 8).ok_or_else(truncated)?;
        cursor += 8;
        if header != KD_MAGIC {
            return Err(VectorError::Canonical {
                detail: "kd_tree sidecar has a bad magic".into(),
            });
        }
        let version = read_u32(bytes, &mut cursor)?;
        if version != KD_FORMAT_VERSION {
            return Err(VectorError::Canonical {
                detail: format!("kd_tree sidecar version {version} unsupported"),
            });
        }
        let dim = read_u32(bytes, &mut cursor)? as usize;
        let count = read_u64(bytes, &mut cursor)? as usize;
        let mut entries = Vec::with_capacity(count);
        for _ in 0..count {
            let id_len = read_u32(bytes, &mut cursor)? as usize;
            let id_bytes = bytes
                .get(cursor..cursor + id_len)
                .ok_or_else(truncated)?;
            cursor += id_len;
            let id = String::from_utf8(id_bytes.to_vec()).map_err(|e| VectorError::Canonical {
                detail: format!("kd_tree sidecar id is not utf8: {e}"),
            })?;
            let mut vector = Vec::with_capacity(dim);
            for _ in 0..dim {
                vector.push(read_f32(bytes, &mut cursor)?);
            }
            entries.push(IndexEntry { id, vector });
        }
        Self::build(entries, metric)
    }
}

fn truncated() -> VectorError {
    VectorError::Canonical {
        detail: "kd_tree sidecar is truncated".into(),
    }
}

fn kd_construction_error(err: kiddo::kd_tree::ConstructionError) -> VectorError {
    VectorError::Internal {
        detail: format!("kd_tree construction failed: {err}"),
    }
}

fn read_u32(bytes: &[u8], cursor: &mut usize) -> Result<u32, VectorError> {
    let slice = bytes.get(*cursor..*cursor + 4).ok_or_else(truncated)?;
    *cursor += 4;
    Ok(u32::from_le_bytes(slice.try_into().unwrap()))
}

fn read_u64(bytes: &[u8], cursor: &mut usize) -> Result<u64, VectorError> {
    let slice = bytes.get(*cursor..*cursor + 8).ok_or_else(truncated)?;
    *cursor += 8;
    Ok(u64::from_le_bytes(slice.try_into().unwrap()))
}

fn read_f32(bytes: &[u8], cursor: &mut usize) -> Result<f32, VectorError> {
    let slice = bytes.get(*cursor..*cursor + 4).ok_or_else(truncated)?;
    *cursor += 4;
    Ok(f32::from_le_bytes(slice.try_into().unwrap()))
}

impl VectorIndex for KdTreeIndex {
    fn kind(&self) -> IndexKind {
        IndexKind::KdTree
    }

    fn metric(&self) -> VectorMetric {
        self.metric
    }

    fn len(&self) -> usize {
        self.entries.len()
    }

    fn search(&self, query: &[f32], k: usize) -> Vec<(String, f32)> {
        if k == 0 || self.entries.is_empty() || query.len() != self.dim {
            return Vec::new();
        }
        let kk = k.min(self.entries.len());
        let max_qty = NonZeroUsize::new(kk).unwrap();
        let items: Vec<u32> = match self.dim {
            2 => {
                let tree = self.tree2.as_ref().unwrap();
                let q = [query[0], query[1]];
                tree.query(&q)
                    .nearest_n::<SquaredEuclidean<f32>>(max_qty)
                    .execute()
                    .into_iter()
                    .map(|r| r.item)
                    .collect()
            }
            3 => {
                let tree = self.tree3.as_ref().unwrap();
                let q = [query[0], query[1], query[2]];
                tree.query(&q)
                    .nearest_n::<SquaredEuclidean<f32>>(max_qty)
                    .execute()
                    .into_iter()
                    .map(|r| r.item)
                    .collect()
            }
            _ => return Vec::new(),
        };
        let mut scored: Vec<(String, f32)> = items
            .into_iter()
            .map(|i| {
                let entry = &self.entries[i as usize];
                (
                    entry.id.clone(),
                    score(self.metric, &entry.vector, query),
                )
            })
            .collect();
        order_scored(&mut scored, self.metric);
        scored.truncate(k);
        scored
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::index::plain::brute_force_topk;

    fn fixture(n: usize) -> Vec<IndexEntry> {
        (0..n)
            .map(|i| IndexEntry {
                id: format!("p{i:02}"),
                vector: vec![(i % 13) as f32, (i % 7) as f32],
            })
            .collect()
    }

    /// T087 (FR-043): the `kiddo` primitive returns the same nearest set as
    /// brute force on a low-dim fixture.
    #[test]
    fn kdtree_matches_brute_force_on_low_dim() {
        let entries = fixture(50);
        let index = KdTreeIndex::build(entries.clone(), VectorMetric::Euclid).unwrap();
        assert_eq!(index.kind(), IndexKind::KdTree);
        assert_eq!(index.dim(), 2);
        assert_eq!(index.len(), 50);

        let query = [3.0f32, 2.0];
        let got: Vec<String> = index.search(&query, 5).into_iter().map(|(id, _)| id).collect();
        let truth = brute_force_topk(&entries, &query, VectorMetric::Euclid, 5)
            .into_iter()
            .map(|(id, _)| id)
            .collect::<Vec<_>>();
        assert_eq!(got, truth);
    }

    /// T087 (FR-043; FR-042): an unsuitable metric or dimension is refused so the
    /// engine can degrade to exact.
    #[test]
    fn unsuitable_metric_and_dimension_are_refused() {
        assert!(KdTreeIndex::build(fixture(4), VectorMetric::Cosine).is_err());
        let high_dim: Vec<IndexEntry> = (0..4)
            .map(|i| IndexEntry {
                id: format!("p{i}"),
                vector: vec![i as f32; 8],
            })
            .collect();
        assert!(KdTreeIndex::build(high_dim, VectorMetric::Euclid).is_err());
        assert_eq!(KdTreeIndex::supported_dims(), &[2, 3]);
    }

    /// T087 (FR-043; R26): our own serialization round-trips and still searches
    /// identically.
    #[test]
    fn our_own_serialization_round_trips() {
        let entries = fixture(37);
        let index = KdTreeIndex::build(entries.clone(), VectorMetric::Euclid).unwrap();
        let bytes = index.to_bytes();
        let restored = KdTreeIndex::from_bytes(&bytes, VectorMetric::Euclid).unwrap();
        assert_eq!(restored.len(), 37);
        assert_eq!(restored.dim(), 2);

        let query = [7.0f32, 4.0];
        let a: Vec<String> = index.search(&query, 4).into_iter().map(|(id, _)| id).collect();
        let b: Vec<String> = restored.search(&query, 4).into_iter().map(|(id, _)| id).collect();
        assert_eq!(a, b);

        // A truncated/corrupt sidecar is refused.
        assert!(KdTreeIndex::from_bytes(&bytes[..10], VectorMetric::Euclid).is_err());
    }
}
