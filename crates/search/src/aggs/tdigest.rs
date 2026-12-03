//! In-house bounded sketches for the approximate aggregations (`T091`;
//! `FR-OS-708`, `FR-OS-1703`).
//!
//! No external crate: [`TDigest`] is a merging t-digest with the `k1` scale
//! function and a hard centroid cap, and [`Hll`] is a dense HyperLogLog with a
//! fixed register count. Both are bounded by construction, so a hostile request
//! cannot grow them without limit; the declared tolerances are asserted in the
//! tests below against an exact sort over 10^5 samples.
//!
//! | Sketch | Declared bound | Memory bound |
//! |---|---|---|
//! | `TDigest` rank error | `2 / compression` | `MAX_CENTROID_FACTOR × compression` centroids |
//! | `Hll` relative error | `1.04 / sqrt(m)` (`m = 2^precision`) | `m` bytes, `m ≤ 2^16` |

use std::f64::consts::PI;

/// Centroids are capped at `factor × compression`, so a digest built from any
/// number of samples stops growing at the declared footprint.
const MAX_CENTROID_FACTOR: usize = 4;
/// The smallest digest keeps at least this many centroids.
const MIN_CENTROIDS: usize = 16;

/// One t-digest centroid: a mean and the number of samples it summarizes.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Centroid {
    pub mean: f64,
    pub weight: f64,
}

/// A bounded merging t-digest.
#[derive(Debug, Clone)]
pub struct TDigest {
    compression: f64,
    max_centroids: usize,
    centroids: Vec<Centroid>,
    buffer: Vec<f64>,
    count: u64,
    min: f64,
    max: f64,
}

impl TDigest {
    /// A digest with the requested `compression` (a larger value is more exact).
    pub fn new(compression: f64) -> Self {
        let compression = if compression.is_finite() && compression >= 20.0 {
            compression
        } else {
            // The documented default and the floor: a compression below 20 makes
            // the declared `2 / compression` bound wider than 10 %, which the
            // percentile contract does not allow.
            100.0
        };
        let max_centroids = ((compression as usize) * MAX_CENTROID_FACTOR).max(MIN_CENTROIDS);
        Self {
            compression,
            max_centroids,
            centroids: Vec::new(),
            buffer: Vec::new(),
            count: 0,
            min: f64::INFINITY,
            max: f64::NEG_INFINITY,
        }
    }

    pub fn compression(&self) -> f64 {
        self.compression
    }

    /// The declared rank-error bound at this compression.
    pub fn rank_error(&self) -> f64 {
        2.0 / self.compression
    }

    /// The hard centroid cap; the digest never exceeds it.
    pub fn max_centroids(&self) -> usize {
        self.max_centroids
    }

    pub fn centroid_count(&self) -> usize {
        self.centroids.len()
    }

    pub fn count(&self) -> u64 {
        self.count
    }

    pub fn is_empty(&self) -> bool {
        self.count == 0
    }

    /// Add one sample.
    pub fn add(&mut self, value: f64) {
        if !value.is_finite() {
            return;
        }
        self.count += 1;
        self.min = self.min.min(value);
        self.max = self.max.max(value);
        self.buffer.push(value);
        let buffer_limit = (self.max_centroids / 4).max(64);
        if self.buffer.len() >= buffer_limit {
            self.compress();
        }
    }

    /// Add many samples.
    pub fn extend(&mut self, values: impl IntoIterator<Item = f64>) {
        for value in values {
            self.add(value);
        }
    }

    fn compress(&mut self) {
        if self.buffer.is_empty() {
            return;
        }
        let mut points = std::mem::take(&mut self.centroids);
        points.extend(self.buffer.drain(..).map(|value| Centroid {
            mean: value,
            weight: 1.0,
        }));
        points.sort_by(|left, right| {
            left.mean
                .partial_cmp(&right.mean)
                .unwrap_or(std::cmp::Ordering::Equal)
        });
        let total: f64 = points.iter().map(|point| point.weight).sum();
        let mut merged: Vec<Centroid> = Vec::new();
        let mut running = 0.0f64;
        let mut current: Option<Centroid> = None;
        for point in points {
            match current {
                None => current = Some(point),
                Some(mut acc) => {
                    let q_start = running / total;
                    let q_end = (running + acc.weight + point.weight) / total;
                    if k(q_end, self.compression) - k(q_start, self.compression) <= 1.0 {
                        let weight = acc.weight + point.weight;
                        acc.mean = (acc.mean * acc.weight + point.mean * point.weight) / weight;
                        acc.weight = weight;
                        current = Some(acc);
                    } else {
                        running += acc.weight;
                        merged.push(acc);
                        current = Some(point);
                    }
                }
            }
        }
        if let Some(acc) = current {
            merged.push(acc);
        }
        // A pathological distribution can still push the merge above the cap;
        // fold neighbours pairwise until the declared bound holds.
        while merged.len() > self.max_centroids {
            let mut folded = Vec::with_capacity(merged.len().div_ceil(2));
            let mut iter = merged.into_iter();
            while let Some(mut left) = iter.next() {
                match iter.next() {
                    Some(right) => {
                        let weight = left.weight + right.weight;
                        left.mean = (left.mean * left.weight + right.mean * right.weight) / weight;
                        left.weight = weight;
                        folded.push(left);
                    }
                    None => folded.push(left),
                }
            }
            merged = folded;
        }
        self.centroids = merged;
    }

    /// The value at quantile `q` (`0..=1`), linearly interpolated between
    /// centroid means. `None` for an empty digest.
    pub fn percentile(&mut self, q: f64) -> Option<f64> {
        if self.count == 0 {
            return None;
        }
        self.compress();
        let q = q.clamp(0.0, 1.0);
        if q == 0.0 {
            return Some(self.min);
        }
        if q == 1.0 {
            return Some(self.max);
        }
        let total: f64 = self.centroids.iter().map(|point| point.weight).sum();
        let target = q * total;
        let mut running = 0.0f64;
        for (index, point) in self.centroids.iter().enumerate() {
            let left = running;
            running += point.weight;
            if running >= target {
                let center = left + point.weight / 2.0;
                if index == 0 {
                    if target <= center {
                        return Some(self.min);
                    }
                }
                let next = self.centroids.get(index + 1);
                let Some(next) = next else {
                    return Some(self.max);
                };
                let next_center = running + next.weight / 2.0;
                let span = next_center - center;
                if span <= 0.0 {
                    return Some(point.mean);
                }
                let ratio = ((target - center) / span).clamp(0.0, 1.0);
                return Some(point.mean + ratio * (next.mean - point.mean));
            }
        }
        Some(self.max)
    }

    /// The fraction of samples `<= value`, i.e. the percentile rank.
    pub fn percentile_rank(&mut self, value: f64) -> Option<f64> {
        if self.count == 0 {
            return None;
        }
        self.compress();
        if value < self.min {
            return Some(0.0);
        }
        if value >= self.max {
            return Some(100.0);
        }
        let total: f64 = self.centroids.iter().map(|point| point.weight).sum();
        let mut previous = self.centroids[0];
        if value <= previous.mean {
            return Some(0.0);
        }
        let mut running = previous.weight;
        for point in self.centroids.iter().skip(1) {
            if value <= point.mean {
                let span = point.mean - previous.mean;
                let ratio = if span <= 0.0 {
                    0.0
                } else {
                    (value - previous.mean) / span
                };
                let below = running - previous.weight + previous.weight * ratio;
                return Some((below / total * 100.0).clamp(0.0, 100.0));
            }
            previous = *point;
            running += point.weight;
        }
        Some(100.0)
    }
}

/// The `k1` scale function: `k(q) = compression · (asin(2q − 1) + π/2) / π`.
fn k(q: f64, compression: f64) -> f64 {
    let q = q.clamp(0.0, 1.0);
    compression * ((2.0 * q - 1.0).clamp(-1.0, 1.0).asin() + PI / 2.0) / PI
}

/// The smallest precision the dense HLL accepts (`2^4 = 16` registers).
pub const MIN_PRECISION: u8 = 4;
/// The largest precision the dense HLL accepts (`2^16 = 65 536` bytes).
pub const MAX_PRECISION: u8 = 16;

/// A dense HyperLogLog over 64-bit FNV-1a hashes.
#[derive(Debug, Clone)]
pub struct Hll {
    precision: u8,
    registers: Vec<u8>,
}

impl Hll {
    /// Build with `precision` in `[4, 16]`, clamped to that range.
    pub fn new(precision: u8) -> Self {
        let precision = precision.clamp(MIN_PRECISION, MAX_PRECISION);
        Self {
            precision,
            registers: vec![0; 1usize << precision],
        }
    }

    /// The precision `cardinality`'s `precision_threshold` maps onto.
    ///
    /// `precision_threshold` is the cardinality below which the sketch's relative
    /// error is smallest; the register count is the next power of two, capped by
    /// [`MAX_PRECISION`] so the footprint stays under 64 KiB.
    pub fn for_threshold(threshold: u32) -> Self {
        let requested = threshold.max(16) as f64;
        let precision = requested.log2().ceil().clamp(
            f64::from(MIN_PRECISION),
            f64::from(MAX_PRECISION),
        ) as u8;
        Self::new(precision)
    }

    pub fn precision(&self) -> u8 {
        self.precision
    }

    pub fn register_count(&self) -> usize {
        self.registers.len()
    }

    /// The declared relative-error bound `1.04 / sqrt(m)`.
    pub fn relative_error(&self) -> f64 {
        1.04 / (self.registers.len() as f64).sqrt()
    }

    /// Add a hashed value.
    pub fn add_hash(&mut self, hash: u64) {
        let index = (hash >> (64 - u32::from(self.precision))) as usize;
        let rest = hash << self.precision;
        let rank = rest.leading_zeros().saturating_add(1) as u8;
        let rank = rank.min(64 - self.precision + 1);
        if rank > self.registers[index] {
            self.registers[index] = rank;
        }
    }

    /// Add a value through the in-tree FNV-1a hash.
    pub fn add(&mut self, bytes: &[u8]) {
        self.add_hash(fnv1a64(bytes));
    }

    /// Add an already-rendered term string.
    pub fn add_str(&mut self, text: &str) {
        self.add(text.as_bytes());
    }

    /// The estimated distinct count.
    pub fn estimate(&self) -> u64 {
        let m = self.registers.len() as f64;
        let alpha = 0.7213 / (1.0 + 1.079 / m);
        let mut sum = 0.0f64;
        let mut zeros = 0usize;
        for register in &self.registers {
            sum += 2f64.powi(-i32::from(*register));
            if *register == 0 {
                zeros += 1;
            }
        }
        let raw = alpha * m * m / sum;
        let estimate = if raw <= 2.5 * m && zeros > 0 {
            // Linear counting is exact-ish in the small-cardinality region.
            m * (m / zeros as f64).ln()
        } else if raw > (1u64 << 32) as f64 / 30.0 {
            let two64 = 2f64.powi(64);
            -two64 * (1.0 - raw / two64).ln()
        } else {
            raw
        };
        if estimate.is_finite() && estimate >= 0.0 {
            estimate.round() as u64
        } else {
            0
        }
    }
}

/// FNV-1a over the bytes, with the standard 64-bit basis, then the splitmix64
/// finalizer so the high bits HLL indexes on are well mixed even for short,
/// sequential inputs.
fn fnv1a64(bytes: &[u8]) -> u64 {
    let mut hash = 0xcbf2_9ce4_8422_2325u64;
    for byte in bytes {
        hash ^= u64::from(*byte);
        hash = hash.wrapping_mul(0x0000_0100_0000_01b3);
    }
    hash ^= hash >> 30;
    hash = hash.wrapping_mul(0xbf58_476d_1ce4_e5b9);
    hash ^= hash >> 27;
    hash = hash.wrapping_mul(0x94d0_49bb_1331_11eb);
    hash ^ (hash >> 31)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Deterministic 10^5 samples: a skewed distribution with ties, so the
    /// percentile check is not a uniform-only accident.
    fn samples() -> Vec<f64> {
        (0..100_000u64)
            .map(|index| {
                let unit = (index % 1000) as f64 / 1000.0;
                // A long tail plus repeated values.
                (unit * unit * 500.0) + ((index % 7) as f64)
            })
            .collect()
    }

    #[test]
    fn tdigest_percentiles_stay_within_the_declared_rank_error() {
        let mut digest = TDigest::new(100.0);
        let values = samples();
        digest.extend(values.iter().copied());
        let mut sorted = values.clone();
        sorted.sort_by(|left, right| left.partial_cmp(right).unwrap());
        let declared = digest.rank_error();
        assert!(declared <= 0.02, "declared bound {declared}");
        for percent in [1.0, 5.0, 25.0, 50.0, 75.0, 90.0, 95.0, 99.0] {
            let q = percent / 100.0;
            let approximate = digest.percentile(q).expect("non-empty");
            // Rank error: where the exact sorted sample rank lands for the
            // approximate value, compared with the requested quantile.
            let rank = sorted.partition_point(|value| *value <= approximate) as f64
                / sorted.len() as f64;
            assert!(
                (rank - q).abs() <= declared,
                "p{percent}: approximate {approximate} at rank {rank}, bound {declared}"
            );
        }
    }

    #[test]
    fn tdigest_percentile_ranks_stay_within_the_declared_rank_error() {
        let mut digest = TDigest::new(100.0);
        let values = samples();
        digest.extend(values.iter().copied());
        let mut sorted = values.clone();
        sorted.sort_by(|left, right| left.partial_cmp(right).unwrap());
        let declared = digest.rank_error();
        for q in [0.05, 0.25, 0.5, 0.9, 0.99] {
            let exact = sorted[((sorted.len() as f64 * q) as usize).min(sorted.len() - 1)];
            let approximate = digest.percentile_rank(exact).expect("non-empty") / 100.0;
            assert!(
                (approximate - q).abs() <= declared,
                "rank({exact}) = {approximate}, expected {q}, bound {declared}"
            );
        }
    }

    #[test]
    fn tdigest_memory_stops_growing_at_the_cap() {
        let mut digest = TDigest::new(50.0);
        let cap = digest.max_centroids();
        assert_eq!(cap, 200);
        for index in 0..1_000_000u64 {
            digest.add((index % 100_000) as f64);
            if index % 50_000 == 0 {
                assert!(
                    digest.centroid_count() <= cap,
                    "{} centroids exceeds the {cap} cap",
                    digest.centroid_count()
                );
            }
        }
        assert!(digest.centroid_count() <= cap);
        assert_eq!(digest.count(), 1_000_000);
    }

    #[test]
    fn empty_digest_has_no_percentile() {
        let mut digest = TDigest::new(100.0);
        assert!(digest.percentile(0.5).is_none());
        assert!(digest.percentile_rank(1.0).is_none());
        digest.add(4.0);
        assert_eq!(digest.percentile(0.0), Some(4.0));
        assert_eq!(digest.percentile(1.0), Some(4.0));
        assert_eq!(digest.percentile(0.5), Some(4.0));
    }

    #[test]
    fn hll_estimates_within_the_declared_relative_error() {
        let mut hll = Hll::for_threshold(3000);
        for index in 0..100_000u64 {
            hll.add(&index.to_le_bytes());
        }
        let estimate = hll.estimate() as f64;
        let error = (estimate - 100_000.0).abs() / 100_000.0;
        let declared = hll.relative_error();
        // `1.04 / sqrt(m)` is the standard error of the estimator, not a hard
        // ceiling; a deterministic 10^5 sample must stay inside two standard
        // deviations.
        assert!(
            error <= 2.0 * declared,
            "estimate {estimate} error {error} exceeds {}",
            2.0 * declared
        );
        assert_eq!(hll.register_count(), 4096);
    }

    #[test]
    fn hll_memory_is_fixed_by_precision() {
        let mut hll = Hll::new(10);
        for index in 0..500_000u64 {
            hll.add(&index.to_le_bytes());
        }
        assert_eq!(hll.register_count(), 1024);
        // The estimate stays sane well past the register count.
        let estimate = hll.estimate();
        assert!(estimate > 450_000 && estimate < 550_000, "{estimate}");
        assert_eq!(Hll::new(1).precision(), MIN_PRECISION);
        assert_eq!(Hll::new(64).precision(), MAX_PRECISION);
    }
}
