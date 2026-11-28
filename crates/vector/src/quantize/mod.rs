//! Scalar/PQ/binary/packed quantization + search-time rescore (020 T081–T084).
//!
//! Quantization is an **index/search representation only** (FR-050/FR-052): the
//! canonical point vector stays at full precision and `with_vector=true` returns
//! it unchanged. A [`Quantizer`] is trained once (on the bounded blocking pool,
//! constitution II) and encodes every indexed vector into a [`Code`]; search
//! reconstructs an approximate vector from the code and scores it with the
//! metric. The four capability-table modes are:
//!
//! * **scalar int8** — per-dimension `min`/`scale`, 8-bit codes (FR-050);
//! * **product** — split into subvectors, a k-means codebook per subvector;
//! * **binary** — the sign bit of every dimension;
//! * **packed / TurboQuant-style** — 4-bit codes in a deterministic permutation
//!   of the dimensions (decorrelation of the stored code order).
//!
//! `ignore`/`exact` bypass quantization entirely (handled by the engine); this
//! module never mutates the stored value (FR-051/FR-052).

use crate::index::{order_scored, IndexEntry};
use crate::metric::score;
use crate::model::config::QuantizationConfig;
use crate::model::named_vector::{NamedVector, QuantizationMode, QuantizationSetting};
use spacestorage_types::VectorMetric;

/// The effective quantization setting for a named vector: the per-vector setting
/// overrides the collection-level [`QuantizationConfig`] (FR-050/FR-090).
pub fn effective_quantization(
    named: &NamedVector,
    config: &QuantizationConfig,
) -> Option<QuantizationSetting> {
    if let Some(setting) = &named.quantization {
        return Some(setting.clone());
    }
    config.mode.map(|mode| QuantizationSetting {
        mode,
        rescore: config.rescore,
        oversampling: config.oversampling,
        ignore: config.ignore,
    })
}

/// A trained quantizer: the mode, the dimensionality, and the trained parameters.
#[derive(Debug, Clone)]
pub struct Quantizer {
    mode: QuantizationMode,
    dims: usize,
    repr: Repr,
}

/// The trained parameters for one mode.
#[derive(Debug, Clone)]
enum Repr {
    /// Scalar int8: per-dimension minimum and step (`(max-min)/255`).
    ScalarInt8 { min: Vec<f32>, scale: Vec<f32> },
    /// Product quantization: subvector width + one k-means codebook per subvector.
    Product {
        sub_dims: usize,
        codebooks: Vec<Vec<Vec<f32>>>,
    },
    /// Binary: the sign bit of every dimension (no trained parameters).
    Binary,
    /// Packed 4-bit: a deterministic dimension permutation + per-slot min/step.
    Packed {
        permutation: Vec<usize>,
        min: Vec<f32>,
        scale: Vec<f32>,
    },
}

/// One encoded vector in the mode-specific representation.
#[derive(Debug, Clone)]
enum Code {
    /// 8-bit code per dimension (0..=255).
    ScalarInt8(Vec<u8>),
    /// One codebook index per subvector.
    Product(Vec<u8>),
    /// One sign bit (0/1) per dimension.
    Binary(Vec<u8>),
    /// One 4-bit code (0..=15) per dimension, in permuted slot order.
    Packed(Vec<u8>),
}

impl Quantizer {
    /// The quantization mode.
    pub fn mode(&self) -> QuantizationMode {
        self.mode
    }

    /// The dimensionality the quantizer was trained for.
    pub fn dims(&self) -> usize {
        self.dims
    }

    /// Train a quantizer for `mode` over the indexed vectors (FR-050). Pure CPU
    /// work — the engine calls this on the bounded blocking pool.
    pub fn train(entries: &[IndexEntry], mode: QuantizationMode, dims: usize) -> Self {
        let dims = dims.max(1);
        let repr = match mode {
            QuantizationMode::ScalarInt8 => train_scalar(entries, dims, 255.0),
            QuantizationMode::Packed => train_packed(entries, dims, 15.0),
            QuantizationMode::Binary => Repr::Binary,
            QuantizationMode::Product => train_product(entries, dims),
        };
        Self { mode, dims, repr }
    }

    /// Encode one full-precision vector into its code.
    fn encode(&self, v: &[f32]) -> Code {
        match &self.repr {
            Repr::ScalarInt8 { min, scale } => {
                let q = (0..self.dims)
                    .map(|d| {
                        let x = (get(v, d) - min[d]) / scale[d];
                        x.round().clamp(0.0, 255.0) as u8
                    })
                    .collect();
                Code::ScalarInt8(q)
            }
            Repr::Binary => {
                let bits = (0..self.dims)
                    .map(|d| u8::from(get(v, d) >= 0.0))
                    .collect();
                Code::Binary(bits)
            }
            Repr::Packed {
                permutation,
                min,
                scale,
            } => {
                let q = permutation
                    .iter()
                    .enumerate()
                    .map(|(slot, &dim)| {
                        let x = (get(v, dim) - min[slot]) / scale[slot];
                        x.round().clamp(0.0, 15.0) as u8
                    })
                    .collect();
                Code::Packed(q)
            }
            Repr::Product {
                sub_dims,
                codebooks,
            } => {
                let mut codes = Vec::with_capacity(codebooks.len());
                for (s, book) in codebooks.iter().enumerate() {
                    let start = s * sub_dims;
                    let mut best = 0usize;
                    let mut best_d = f32::INFINITY;
                    for (ci, centroid) in book.iter().enumerate() {
                        let mut d = 0.0f32;
                        for k in 0..*sub_dims {
                            let x = get(v, start + k) - centroid[k];
                            d += x * x;
                        }
                        if d < best_d {
                            best_d = d;
                            best = ci;
                        }
                    }
                    codes.push(best as u8);
                }
                Code::Product(codes)
            }
        }
    }

    /// Reconstruct an approximate vector from its code.
    fn decode(&self, code: &Code) -> Vec<f32> {
        match (code, &self.repr) {
            (Code::ScalarInt8(q), Repr::ScalarInt8 { min, scale }) => (0..self.dims)
                .map(|d| min[d] + q[d] as f32 * scale[d])
                .collect(),
            (Code::Binary(bits), Repr::Binary) => bits
                .iter()
                .map(|b| if *b == 1 { 1.0 } else { -1.0 })
                .collect(),
            (
                Code::Packed(q),
                Repr::Packed {
                    permutation,
                    min,
                    scale,
                },
            ) => {
                let mut out = vec![0.0f32; self.dims];
                for (slot, &dim) in permutation.iter().enumerate() {
                    out[dim] = min[slot] + q[slot] as f32 * scale[slot];
                }
                out
            }
            (
                Code::Product(codes),
                Repr::Product {
                    sub_dims,
                    codebooks,
                },
            ) => {
                let mut out = vec![0.0f32; sub_dims * codebooks.len()];
                for (s, book) in codebooks.iter().enumerate() {
                    let centroid = &book[codes[s] as usize];
                    for k in 0..*sub_dims {
                        out[s * sub_dims + k] = centroid[k];
                    }
                }
                out.truncate(self.dims);
                out
            }
            _ => vec![0.0; self.dims],
        }
    }

    /// A round trip: encode then decode (used by tests / property checks).
    pub fn round_trip(&self, v: &[f32]) -> Vec<f32> {
        self.decode(&self.encode(v))
    }
}

/// A trained quantized index: the quantizer, the metric, and one code per entry
/// (FR-050). Search here is approximate; the engine applies `rescore`/
/// `oversampling`/`ignore` on top (FR-051).
#[derive(Clone)]
pub struct QuantizedIndex {
    quantizer: Quantizer,
    metric: VectorMetric,
    codes: Vec<(String, Code)>,
}

impl QuantizedIndex {
    /// Build the index by encoding every entry.
    pub fn build(entries: Vec<IndexEntry>, metric: VectorMetric, quantizer: Quantizer) -> Self {
        let codes = entries
            .into_iter()
            .map(|e| (e.id, quantizer.encode(&e.vector)))
            .collect();
        Self {
            quantizer,
            metric,
            codes,
        }
    }

    pub fn len(&self) -> usize {
        self.codes.len()
    }

    pub fn is_empty(&self) -> bool {
        self.codes.is_empty()
    }

    /// The mode this index was built with.
    pub fn mode(&self) -> QuantizationMode {
        self.quantizer.mode
    }

    /// The trained quantizer (for round-trip / precision-recovery checks).
    pub fn quantizer(&self) -> &Quantizer {
        &self.quantizer
    }

    /// Approximate top-`k` `(id, score)` best-first (FR-050). The score is the
    /// metric applied to the reconstructed vector, so ordering is native to the
    /// metric exactly as the exact path's is.
    pub fn approximate(&self, query: &[f32], k: usize) -> Vec<(String, f32)> {
        let mut scored: Vec<(String, f32)> = self
            .codes
            .iter()
            .map(|(id, code)| {
                let recon = self.quantizer.decode(code);
                (id.clone(), score(self.metric, query, &recon))
            })
            .collect();
        order_scored(&mut scored, self.metric);
        scored.truncate(k);
        scored
    }
}

fn get(v: &[f32], i: usize) -> f32 {
    v.get(i).copied().unwrap_or(0.0)
}

fn train_scalar(entries: &[IndexEntry], dims: usize, levels: f32) -> Repr {
    let (min, max) = extent(entries, dims, |e, d| get(&e.vector, d));
    let scale = (0..dims)
        .map(|d| step(min[d], max[d], levels))
        .collect();
    Repr::ScalarInt8 { min, scale }
}

fn train_packed(entries: &[IndexEntry], dims: usize, levels: f32) -> Repr {
    let permutation = permutation(dims);
    let (min, max) = extent(entries, dims, |e, d| {
        // Indexed by slot: slot `d` reads the (permuted) original dimension.
        get(&e.vector, permutation[d])
    });
    let scale = (0..dims)
        .map(|slot| step(min[slot], max[slot], levels))
        .collect();
    Repr::Packed {
        permutation,
        min,
        scale,
    }
}

fn train_product(entries: &[IndexEntry], dims: usize) -> Repr {
    let subvectors = dims.min(8).max(1);
    let sub_dims = dims.div_ceil(subvectors);
    let padded = subvectors * sub_dims;
    let points: Vec<Vec<f32>> = entries
        .iter()
        .map(|e| {
            let mut v = vec![0.0f32; padded];
            for d in 0..dims {
                v[d] = get(&e.vector, d);
            }
            v
        })
        .collect();
    let k = points.len().clamp(1, 16);
    let mut codebooks = Vec::with_capacity(subvectors);
    for s in 0..subvectors {
        let start = s * sub_dims;
        let sub: Vec<Vec<f32>> = points
            .iter()
            .map(|p| p[start..start + sub_dims].to_vec())
            .collect();
        codebooks.push(kmeans(&sub, k, sub_dims, 8));
    }
    Repr::Product {
        sub_dims,
        codebooks,
    }
}

/// The per-dimension `(min, max)` extent over the entries (zeros when empty).
fn extent(entries: &[IndexEntry], dims: usize, accessor: impl Fn(&IndexEntry, usize) -> f32) -> (Vec<f32>, Vec<f32>) {
    let mut min = vec![f32::INFINITY; dims];
    let mut max = vec![f32::NEG_INFINITY; dims];
    for e in entries {
        for d in 0..dims {
            let x = accessor(e, d);
            if x < min[d] {
                min[d] = x;
            }
            if x > max[d] {
                max[d] = x;
            }
        }
    }
    if entries.is_empty() {
        min = vec![0.0; dims];
        max = vec![0.0; dims];
    }
    (min, max)
}

/// The quantization step for a dimension with range `[lo, hi]` over `levels`
/// buckets; a degenerate (or non-finite) range falls back to `1.0` so the code is
/// always finite.
fn step(lo: f32, hi: f32, levels: f32) -> f32 {
    let s = (hi - lo) / levels;
    if s > 0.0 && s.is_finite() {
        s
    } else {
        1.0
    }
}

/// A deterministic Fisher-Yates permutation of `0..dims`, seeded from the
/// dimensionality so the packed code order is decorrelated but reproducible.
fn permutation(dims: usize) -> Vec<usize> {
    let mut idx: Vec<usize> = (0..dims).collect();
    let mut state: u64 = 0x9E37_79B9_7F4A_7C15 ^ dims as u64;
    for i in (1..dims).rev() {
        state = state
            .wrapping_mul(6_364_136_223_846_793_005)
            .wrapping_add(1_442_695_040_888_963_407);
        let j = ((state >> 33) as usize) % (i + 1);
        idx.swap(i, j);
    }
    idx
}

/// A deterministic k-means (fixed seeds, `iters` Lloyd passes). Returns `k`
/// centroids of width `dim`.
fn kmeans(points: &[Vec<f32>], k: usize, dim: usize, iters: usize) -> Vec<Vec<f32>> {
    if points.is_empty() {
        return vec![vec![0.0; dim]];
    }
    let k = k.min(points.len()).max(1);
    let mut centroids: Vec<Vec<f32>> = (0..k)
        .map(|i| {
            let mut c = points[i * points.len() / k].clone();
            c.resize(dim, 0.0);
            c
        })
        .collect();
    for _ in 0..iters {
        let mut sums = vec![vec![0.0f32; dim]; k];
        let mut counts = vec![0usize; k];
        for p in points {
            let mut best = 0usize;
            let mut best_d = f32::INFINITY;
            for (ci, c) in centroids.iter().enumerate() {
                let mut d = 0.0f32;
                for i in 0..dim {
                    let x = p.get(i).copied().unwrap_or(0.0) - c[i];
                    d += x * x;
                }
                if d < best_d {
                    best_d = d;
                    best = ci;
                }
            }
            counts[best] += 1;
            for i in 0..dim {
                sums[best][i] += p.get(i).copied().unwrap_or(0.0);
            }
        }
        for ci in 0..k {
            if counts[ci] > 0 {
                for i in 0..dim {
                    centroids[ci][i] = sums[ci][i] / counts[ci] as f32;
                }
            }
        }
    }
    centroids
}

#[cfg(test)]
mod tests {
    use super::*;

    fn entries() -> Vec<IndexEntry> {
        vec![
            IndexEntry { id: "a".into(), vector: vec![1.0, 0.0, 0.0, 0.0] },
            IndexEntry { id: "b".into(), vector: vec![0.9, 0.1, 0.0, 0.0] },
            IndexEntry { id: "c".into(), vector: vec![0.0, 1.0, 0.0, 0.0] },
            IndexEntry { id: "d".into(), vector: vec![0.0, 0.0, 1.0, 0.0] },
            IndexEntry { id: "e".into(), vector: vec![-1.0, 0.0, 0.0, 0.0] },
        ]
    }

    #[test]
    fn every_mode_round_trips_to_the_right_dimensionality() {
        for mode in [
            QuantizationMode::ScalarInt8,
            QuantizationMode::Product,
            QuantizationMode::Binary,
            QuantizationMode::Packed,
        ] {
            let q = Quantizer::train(&entries(), mode, 4);
            assert_eq!(q.mode(), mode);
            let recon = q.round_trip(&[1.0, 0.0, 0.0, 0.0]);
            assert_eq!(recon.len(), 4, "{mode:?}");
            assert!(recon.iter().all(|x| x.is_finite()), "{mode:?} {recon:?}");
        }
    }

    /// T081 (FR-050): scalar int8 reconstructs close to the source for a
    /// well-conditioned fixture.
    #[test]
    fn scalar_int8_is_a_close_reconstruction() {
        let q = Quantizer::train(&entries(), QuantizationMode::ScalarInt8, 4);
        let v = [1.0, 0.0, 0.0, 0.0];
        let recon = q.round_trip(&v);
        for (a, b) in v.iter().zip(&recon) {
            assert!((a - b).abs() < 0.1, "{v:?} -> {recon:?}");
        }
    }

    /// T082–T084 (FR-050): the approximate index returns the nearest point for a
    /// query with well-separated candidates, under every mode.
    #[test]
    fn approximate_returns_the_nearest_point_for_every_mode() {
        for mode in [
            QuantizationMode::ScalarInt8,
            QuantizationMode::Product,
            QuantizationMode::Binary,
            QuantizationMode::Packed,
        ] {
            let q = Quantizer::train(&entries(), mode, 4);
            let index = QuantizedIndex::build(entries(), VectorMetric::Cosine, q);
            assert_eq!(index.mode(), mode);
            let top = index.approximate(&[1.0, 0.0, 0.0, 0.0], 1);
            assert_eq!(top.len(), 1);
            assert_eq!(top[0].0, "a", "{mode:?} top = {top:?}");
        }
    }

    /// T083 (FR-050): packed uses a deterministic permutation of the dimensions
    /// that is stable across trainings and is a real permutation.
    #[test]
    fn packed_permutation_is_deterministic_and_complete() {
        let p1 = permutation(8);
        let p2 = permutation(8);
        assert_eq!(p1, p2);
        let mut sorted = p1.clone();
        sorted.sort_unstable();
        assert_eq!(sorted, (0..8).collect::<Vec<_>>());
    }

    /// T084 (FR-052): product quantization trains per-subvector codebooks; the
    /// k-means is deterministic.
    #[test]
    fn product_codebooks_are_deterministic() {
        let q1 = Quantizer::train(&entries(), QuantizationMode::Product, 4);
        let q2 = Quantizer::train(&entries(), QuantizationMode::Product, 4);
        assert_eq!(
            format!("{:?}", q1.round_trip(&[0.5, 0.5, 0.0, 0.0])),
            format!("{:?}", q2.round_trip(&[0.5, 0.5, 0.0, 0.0]))
        );
    }

    #[test]
    fn empty_entries_still_train_a_usable_quantizer() {
        for mode in [
            QuantizationMode::ScalarInt8,
            QuantizationMode::Product,
            QuantizationMode::Binary,
            QuantizationMode::Packed,
        ] {
            let q = Quantizer::train(&[], mode, 3);
            let recon = q.round_trip(&[1.0, 2.0, 3.0]);
            assert_eq!(recon.len(), 3);
            assert!(recon.iter().all(|x| x.is_finite()), "{mode:?}");
        }
    }

    #[test]
    fn per_vector_setting_overrides_the_collection_config() {
        let mut named = NamedVector::dense("v", 4, "cosine");
        named.quantization = Some(QuantizationSetting {
            mode: QuantizationMode::Binary,
            rescore: true,
            oversampling: 3.0,
            ignore: false,
        });
        let mut config = QuantizationConfig::default();
        config.mode = Some(QuantizationMode::ScalarInt8);
        let setting = effective_quantization(&named, &config).unwrap();
        assert_eq!(setting.mode, QuantizationMode::Binary);
        assert_eq!(setting.oversampling, 3.0);

        // No per-vector setting: the collection config wins.
        named.quantization = None;
        let setting = effective_quantization(&named, &config).unwrap();
        assert_eq!(setting.mode, QuantizationMode::ScalarInt8);

        // Neither set: no quantization.
        config.mode = None;
        assert!(effective_quantization(&named, &config).is_none());
    }
}
