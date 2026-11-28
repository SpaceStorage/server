//! In-house ScaNN partitioning + anisotropic quantization + reorder (020 T093;
//! FR-043; research R5). The `vicinity` crate is a **dev-dependency oracle only**
//! (R30) — never a runtime dependency.
//!
//! The pipeline is genuine ScaNN: (1) k-means **partitioning** into
//! `num_leaves` cells; (2) **anisotropic** residual quantization — the residual
//! is kept at full precision along the partition's principal direction and
//! scalar-quantized (per-dimension scales) orthogonally; (3) search probes the
//! `num_leaves_to_search` nearest centroids, then **reorders** the
//! `reorder_k` approximate candidates with the exact stored vectors. The
//! primitive is approximate, and its descriptor **under-claims** rather than
//! over-claims (FR-153).

use crate::index::{order_scored, IndexEntry, VectorIndex};
use crate::metric::score;
use crate::model::named_vector::IndexKind;
use spacestorage_types::VectorMetric;

/// The conservative recall floor the ScaNN descriptor claims. The measured
/// recall must meet or exceed this — the descriptor under-claims (FR-153).
pub const SCANN_RECALL_FLOOR: f32 = 0.5;

/// ScaNN parameters, matching the registered `scann` ANN descriptor
/// (`num_leaves`, `num_leaves_to_search`, `reorder_k`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ScannParams {
    /// Number of k-means partitions (leaves).
    pub num_leaves: usize,
    /// Number of nearest partitions probed per query.
    pub num_leaves_to_search: usize,
    /// Number of approximate candidates reordered with exact vectors.
    pub reorder_k: usize,
}

impl Default for ScannParams {
    fn default() -> Self {
        Self {
            num_leaves: 8,
            num_leaves_to_search: 4,
            reorder_k: 64,
        }
    }
}

impl ScannParams {
    /// Scale the parameters to a corpus of `n` vectors.
    pub fn for_len(n: usize) -> Self {
        let num_leaves = ((n as f64).sqrt().ceil() as usize).clamp(1, 64);
        Self {
            num_leaves,
            num_leaves_to_search: (num_leaves.div_ceil(2)).max(1),
            reorder_k: (n / 4).clamp(8, 512),
        }
    }

    /// The registered parameter names, in order.
    pub fn param_names() -> [&'static str; 3] {
        ["num_leaves", "num_leaves_to_search", "reorder_k"]
    }
}

/// The ScaNN primitive's honest descriptor (FR-153): it is **approximate**, it
/// never claims exactness, and it states a recall floor as a lower bound.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct ScannDescriptor {
    pub kind: &'static str,
    pub approximate: bool,
    pub exact: bool,
    pub recall_claim: f32,
    pub params: ScannParams,
}

/// An in-house ScaNN index (FR-043).
#[derive(Debug, Clone)]
pub struct ScannIndex {
    entries: Vec<IndexEntry>,
    metric: VectorMetric,
    dim: usize,
    params: ScannParams,
    centroids: Vec<Vec<f32>>,
    members: Vec<Vec<usize>>,
    /// Per-entry partition assignment.
    assignment: Vec<usize>,
    /// Per-partition anisotropic direction (unit vector).
    direction: Vec<Vec<f32>>,
    /// Per-partition per-dimension orthogonal scale.
    scales: Vec<Vec<f32>>,
    /// Per-entry residual projection along the partition direction.
    parallel: Vec<f32>,
    /// Per-entry quantized orthogonal residual.
    codes: Vec<Vec<i8>>,
}

impl ScannIndex {
    /// Build the ScaNN index over `entries` (FR-043; constitution II — the
    /// engine builds this on the bounded blocking pool).
    pub fn build(entries: Vec<IndexEntry>, metric: VectorMetric, params: ScannParams) -> Self {
        let dim = entries.first().map(|e| e.vector.len()).unwrap_or(0);
        let n = entries.len();
        if n == 0 || dim == 0 {
            return Self {
                entries,
                metric,
                dim,
                params,
                centroids: Vec::new(),
                members: Vec::new(),
                assignment: Vec::new(),
                direction: Vec::new(),
                scales: Vec::new(),
                parallel: Vec::new(),
                codes: Vec::new(),
            };
        }

        let k = params.num_leaves.max(1).min(n);
        let centroids = kmeans(&entries, dim, k);
        let mut members = vec![Vec::new(); centroids.len()];
        let mut assignment = vec![0usize; n];
        for (i, entry) in entries.iter().enumerate() {
            let p = nearest_centroid(&centroids, &entry.vector);
            assignment[i] = p;
            members[p].push(i);
        }

        let num_partitions = centroids.len();
        let mut direction = vec![vec![0.0f32; dim]; num_partitions];
        let mut scales = vec![vec![1.0f32; dim]; num_partitions];
        let mut parallel = vec![0.0f32; n];
        let mut codes = vec![vec![0i8; dim]; n];

        for p in 0..num_partitions {
            let centroid = &centroids[p];
            // Principal direction: the normalized mean residual of the partition.
            let mut mean = vec![0.0f32; dim];
            for &i in &members[p] {
                for d in 0..dim {
                    mean[d] += entries[i].vector[d] - centroid[d];
                }
            }
            let norm = mean.iter().map(|x| x * x).sum::<f32>().sqrt();
            if norm > 0.0 {
                for d in 0..dim {
                    direction[p][d] = mean[d] / norm;
                }
            }

            // Orthogonal residual + per-dimension scale.
            let mut ortho: Vec<Vec<f32>> = Vec::with_capacity(members[p].len());
            let mut max_abs = vec![0.0f32; dim];
            for &i in &members[p] {
                let mut o = vec![0.0f32; dim];
                let proj: f32 = (0..dim)
                    .map(|d| (entries[i].vector[d] - centroid[d]) * direction[p][d])
                    .sum();
                parallel[i] = proj;
                for d in 0..dim {
                    o[d] = (entries[i].vector[d] - centroid[d]) - proj * direction[p][d];
                    max_abs[d] = max_abs[d].max(o[d].abs());
                }
                ortho.push(o);
            }
            for d in 0..dim {
                scales[p][d] = if max_abs[d] > 0.0 {
                    max_abs[d] / 127.0
                } else {
                    1.0
                };
            }
            for (local, &i) in members[p].iter().enumerate() {
                for d in 0..dim {
                    let q = (ortho[local][d] / scales[p][d]).round();
                    codes[i][d] = q.clamp(-127.0, 127.0) as i8;
                }
            }
        }

        Self {
            entries,
            metric,
            dim,
            params,
            centroids,
            members,
            assignment,
            direction,
            scales,
            parallel,
            codes,
        }
    }

    /// The parameters in force.
    pub fn params(&self) -> ScannParams {
        self.params
    }

    /// Number of partitions built.
    pub fn partitions(&self) -> usize {
        self.centroids.len()
    }

    /// This index's descriptor (approximate; states its recall floor).
    pub fn descriptor(&self) -> ScannDescriptor {
        ScannDescriptor {
            kind: "scann",
            approximate: true,
            exact: false,
            recall_claim: SCANN_RECALL_FLOOR,
            params: self.params,
        }
    }

    /// The descriptor's conservative recall floor without a built instance
    /// (FR-153). The measured recall must be `>= recall_claim`.
    pub fn descriptor_floor() -> ScannDescriptor {
        ScannDescriptor {
            kind: "scann",
            approximate: true,
            exact: false,
            recall_claim: SCANN_RECALL_FLOOR,
            params: ScannParams::default(),
        }
    }

    /// Reconstruct the anisotropic approximation of entry `i`.
    fn reconstruct(&self, i: usize) -> Vec<f32> {
        let p = self.centroid_of(i);
        let centroid = &self.centroids[p];
        let mut v = vec![0.0f32; self.dim];
        for d in 0..self.dim {
            let ortho = self.codes[i][d] as f32 * self.scales[p][d];
            v[d] = centroid[d] + self.parallel[i] * self.direction[p][d] + ortho;
        }
        v
    }

    fn centroid_of(&self, i: usize) -> usize {
        self.assignment[i]
    }
}

impl VectorIndex for ScannIndex {
    fn kind(&self) -> IndexKind {
        IndexKind::Scann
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
        let probe = self
            .params
            .num_leaves_to_search
            .max(1)
            .min(self.centroids.len());

        // Probe the nearest partitions to the query.
        let mut centroid_scores: Vec<(usize, f32)> = self
            .centroids
            .iter()
            .enumerate()
            .map(|(p, c)| (p, score(self.metric, c, query)))
            .collect();
        order_scored_idx(&mut centroid_scores, self.metric);
        centroid_scores.truncate(probe);

        // Approximate-score every entry in the probed partitions.
        let mut approx: Vec<(usize, f32)> = Vec::new();
        for (p, _) in &centroid_scores {
            for &i in &self.members[*p] {
                approx.push((i, score(self.metric, &self.reconstruct(i), query)));
            }
        }
        order_scored_idx(&mut approx, self.metric);
        let reorder = self.params.reorder_k.max(k);
        approx.truncate(reorder);

        // Reorder with the exact stored vectors (FR-043).
        let mut scored: Vec<(String, f32)> = approx
            .into_iter()
            .map(|(i, _)| {
                let entry = &self.entries[i];
                (entry.id.clone(), score(self.metric, &entry.vector, query))
            })
            .collect();
        order_scored(&mut scored, self.metric);
        scored.truncate(k);
        scored
    }
}

/// Order `(index, score)` pairs best-first under `metric`, tie-broken by index.
fn order_scored_idx(scored: &mut [(usize, f32)], metric: VectorMetric) {
    let larger = crate::metric::larger_better(metric);
    if larger {
        scored.sort_by(|a, b| {
            b.1.partial_cmp(&a.1)
                .unwrap_or(std::cmp::Ordering::Equal)
                .then_with(|| a.0.cmp(&b.0))
        });
    } else {
        scored.sort_by(|a, b| {
            a.1.partial_cmp(&b.1)
                .unwrap_or(std::cmp::Ordering::Equal)
                .then_with(|| a.0.cmp(&b.0))
        });
    }
}

/// Deterministic k-means over the entries (stride init, fixed iterations).
fn kmeans(entries: &[IndexEntry], dim: usize, k: usize) -> Vec<Vec<f32>> {
    if k == 0 {
        return Vec::new();
    }
    let n = entries.len();
    let mut centroids: Vec<Vec<f32>> = (0..k)
        .map(|j| entries[(j * n / k).min(n - 1)].vector.clone())
        .collect();
    for _ in 0..10 {
        let mut sums = vec![vec![0.0f32; dim]; k];
        let mut counts = vec![0usize; k];
        for entry in entries {
            let p = nearest_centroid(&centroids, &entry.vector);
            counts[p] += 1;
            for d in 0..dim {
                sums[p][d] += entry.vector[d];
            }
        }
        for p in 0..k {
            if counts[p] > 0 {
                for d in 0..dim {
                    centroids[p][d] = sums[p][d] / counts[p] as f32;
                }
            }
        }
    }
    centroids
}

fn nearest_centroid(centroids: &[Vec<f32>], vector: &[f32]) -> usize {
    let mut best = 0usize;
    let mut best_dist = f32::INFINITY;
    for (p, c) in centroids.iter().enumerate() {
        let mut d = 0.0f32;
        for (a, b) in c.iter().zip(vector.iter()) {
            d += (a - b) * (a - b);
        }
        if d < best_dist {
            best_dist = d;
            best = p;
        }
    }
    best
}

/// Build the artificial error `build` cannot fail on (kept for API symmetry).
#[allow(dead_code)]
fn unsupported(detail: &str) -> crate::error::VectorError {
    crate::error::VectorError::InvalidParameter {
        parameter: "index",
        detail: detail.to_string(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::index::plain::brute_force_topk;
    use std::collections::HashSet;

    fn fixture(n: usize, dim: usize) -> Vec<IndexEntry> {
        (0..n)
            .map(|i| IndexEntry {
                id: format!("p{i:04}"),
                vector: (0..dim)
                    .map(|d| (((i * 131 + d * 37) % 997) as f32) / 997.0)
                    .collect(),
            })
            .collect()
    }

    fn recall(ours: &[String], truth: &[(String, f32)]) -> f32 {
        let truth: HashSet<&String> = truth.iter().map(|(id, _)| id).collect();
        let hits = ours.iter().filter(|id| truth.contains(id)).count();
        hits as f32 / ours.len().max(1) as f32
    }

    /// T088 (FR-043; SC-005/FR-153; R30): ScaNN's measured recall against the
    /// `vicinity` dev-dependency oracle, and the descriptor under-claims.
    #[test]
    fn scann_recall_is_measured_against_the_vicinity_oracle() {
        let dim = 8;
        let entries = fixture(400, dim);
        let params = ScannParams::for_len(entries.len());
        let index = ScannIndex::build(entries.clone(), VectorMetric::Euclid, params);
        assert_eq!(index.kind(), IndexKind::Scann);
        assert_eq!(index.len(), 400);
        assert!(index.partitions() >= 1);

        // A vicinity HNSW oracle over the same data (dev-dependency; R30).
        let mut oracle = vicinity::hnsw::HNSWIndex::builder(dim)
            .m(16)
            .ef_search(200)
            .metric(vicinity::DistanceMetric::L2)
            .build()
            .expect("vicinity oracle");
        for (i, entry) in entries.iter().enumerate() {
            oracle.add_slice(i as u32, &entry.vector).unwrap();
        }
        oracle.build().unwrap();

        let k = 10;
        let mut total_recall = 0.0f32;
        let mut total_oracle_recall = 0.0f32;
        let queries = 20;
        for q in 0..queries {
            let query: Vec<f32> = (0..dim)
                .map(|d| (((q * 97 + d * 53) % 991) as f32) / 991.0)
                .collect();

            let ours: Vec<String> = index.search(&query, k).into_iter().map(|(id, _)| id).collect();
            let truth = brute_force_topk(&entries, &query, VectorMetric::Euclid, k);
            total_recall += recall(&ours, &truth);

            // The oracle is a cross-check: it must also be a sane reference.
            let oracle_ids: Vec<String> = oracle
                .search(&query, k, 200)
                .unwrap()
                .into_iter()
                .map(|(i, _)| entries[i as usize].id.clone())
                .collect();
            total_oracle_recall += recall(&oracle_ids, &truth);
        }
        let measured = total_recall / queries as f32;
        let oracle_measured = total_oracle_recall / queries as f32;

        // The descriptor under-claims (FR-153): never exact, and its recalled
        // floor is at or below what we actually measure.
        let descriptor = index.descriptor();
        assert!(!descriptor.exact);
        assert!(descriptor.approximate);
        assert_eq!(descriptor.kind, "scann");
        assert!(descriptor.recall_claim < 1.0, "must not claim perfect recall");
        assert!(
            measured >= descriptor.recall_claim,
            "ScaNN descriptor over-claims: claimed {} measured {measured}",
            descriptor.recall_claim
        );
        assert!(measured >= 0.8, "ScaNN recall too low: {measured}");
        assert!(
            oracle_measured >= 0.8,
            "vicinity oracle sanity recall too low: {oracle_measured}"
        );
    }

    /// T088 (FR-153): the descriptor's parameter names match the registered
    /// `scann` ANN descriptor, and the floor descriptor is conservative.
    #[test]
    fn descriptor_matches_registered_scann_params() {
        let catalog = spacestorage_types::TypeCatalog::complete_product();
        let descriptor = catalog.get("scann").expect("scann registered");
        let ann = descriptor.ann.as_ref().expect("scann ann descriptor");
        assert_eq!(ann.params, ScannParams::param_names().to_vec());

        let floor = ScannIndex::descriptor_floor();
        assert!(!floor.exact && floor.approximate);
        assert!(floor.recall_claim > 0.0 && floor.recall_claim < 1.0);
        assert_eq!(floor.kind, "scann");
    }
}
