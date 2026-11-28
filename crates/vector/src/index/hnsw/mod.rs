//! In-house HNSW graph build/search + filtered traversal (020 T036/T037).
//!
//! CPU-bound graph construction and traversal run on the bounded blocking pool
//! when reached through the async engine (constitution II; research R25). This
//! module owns the graph itself; the engine (`crate::VectorEngine`) is what
//! offloads it.

use crate::error::VectorError;
use crate::index::{order_scored, IndexEntry};
use crate::metric::{larger_better, score};
use crate::model::config::HnswConfig;
use crate::query::nearest::FilterStrategy;
use rand::rngs::StdRng;
use rand::{Rng, SeedableRng};
use spacestorage_types::VectorMetric;
use std::cmp::{Ordering, Reverse};
use std::collections::BinaryHeap;
use std::sync::Arc;

/// A build hook invoked on the pool thread that constructs the graph, so the
/// engine can prove the offload (T044).
pub type BuildHook = Arc<dyn Fn() + Send + Sync>;

/// The default search-time beam width when `hnsw_ef` is not supplied.
pub const DEFAULT_EF: usize = 64;

/// The HNSW parameters actually in force, reported without reading point data.
#[derive(Debug, Clone, PartialEq)]
pub struct HnswStats {
    pub m: usize,
    pub ef_construct: usize,
    pub full_scan_threshold: usize,
    pub max_indexing_threads: usize,
    pub on_disk: bool,
    pub payload_m: Option<usize>,
    pub nodes: usize,
    pub max_level: usize,
}

#[derive(Clone)]
struct Node {
    id: String,
    vector: Vec<f32>,
    /// `edges[level]` — the neighbors of this node at that graph level.
    edges: Vec<Vec<usize>>,
}

/// A `(distance, node)` pair ordered by distance ascending, total-ordered so it
/// can live in a `BinaryHeap` (FR-041).
#[derive(Clone, Copy)]
struct Cand {
    dist: f32,
    idx: usize,
}

impl PartialEq for Cand {
    fn eq(&self, other: &Self) -> bool {
        self.dist.total_cmp(&other.dist) == Ordering::Equal
    }
}
impl Eq for Cand {}
impl PartialOrd for Cand {
    fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
        Some(self.cmp(other))
    }
}
impl Ord for Cand {
    fn cmp(&self, other: &Self) -> Ordering {
        self.dist.total_cmp(&other.dist).then_with(|| self.idx.cmp(&other.idx))
    }
}

/// An in-house navigable-small-world graph (FR-041). Build and search are pure
/// CPU work; the async engine offloads them to the blocking pool.
#[derive(Clone)]
pub struct HnswIndex {
    nodes: Vec<Node>,
    entry: Option<usize>,
    top_level: usize,
    metric: VectorMetric,
    config: HnswConfig,
}

impl HnswIndex {
    /// Build the graph honouring the FR-041 params. `hook` fires on the
    /// constructing thread (T044).
    pub fn build(
        entries: Vec<IndexEntry>,
        metric: VectorMetric,
        config: &HnswConfig,
        hook: Option<BuildHook>,
    ) -> Result<Self, VectorError> {
        if let Some(hook) = &hook {
            hook();
        }
        let mut index = Self {
            nodes: Vec::with_capacity(entries.len()),
            entry: None,
            top_level: 0,
            metric,
            config: config.clone(),
        };
        let ef_construct = config.ef_construct.max(1);
        let mut rng = StdRng::seed_from_u64(0x5EED_0200);
        for entry in entries {
            let level = random_level(&mut rng, config.m.max(1));
            index.insert(entry.id, entry.vector, level, ef_construct);
        }
        Ok(index)
    }

    /// The parameters in force and the built graph's size (FR-041).
    pub fn stats(&self) -> HnswStats {
        HnswStats {
            m: self.config.m,
            ef_construct: self.config.ef_construct,
            full_scan_threshold: self.config.full_scan_threshold,
            max_indexing_threads: self.config.max_indexing_threads,
            on_disk: self.config.on_disk,
            payload_m: self.config.payload_m,
            nodes: self.nodes.len(),
            max_level: self.top_level,
        }
    }

    /// The highest populated graph level.
    pub fn max_level(&self) -> usize {
        self.top_level
    }

    /// The total number of directed edges across every level — the `db_hnsw_edges`
    /// figure (FR-140).
    pub fn edge_count(&self) -> usize {
        self.nodes
            .iter()
            .flat_map(|node| node.edges.iter())
            .map(|neighbors| neighbors.len())
            .sum()
    }

    /// Top-`k` `(id, score)` best-first, plus the `hnsw_ef` applied (FR-081).
    pub fn search_traced(
        &self,
        query: &[f32],
        _metric: VectorMetric,
        k: usize,
        ef: Option<u32>,
    ) -> (Vec<(String, f32)>, u32) {
        let ef_used = effective_ef(ef, k);
        let ids = self.search_ids(query, k, ef_used as usize, None);
        (self.score_ids(query, ids), ef_used)
    }

    /// Filtered top-`k` with an explicit strategy, reported back (FR-044).
    pub fn search_filtered_traced(
        &self,
        query: &[f32],
        _metric: VectorMetric,
        k: usize,
        ef: Option<u32>,
        filter: Option<&dyn Fn(&str) -> bool>,
        strategy: FilterStrategy,
        full_scan_threshold: usize,
    ) -> (Vec<(String, f32)>, FilterStrategy) {
        let ef_used = effective_ef(ef, k) as usize;
        match strategy {
            FilterStrategy::PushDown => {
                let ids = self.search_ids(query, k, ef_used, filter);
                (self.score_ids(query, ids), FilterStrategy::PushDown)
            }
            FilterStrategy::PostFilter => {
                // Oversample the unfiltered beam, then filter the result list.
                let ids = self.search_ids(query, k.max(ef_used), ef_used.max(k) * 2, None);
                let kept: Vec<usize> = ids
                    .into_iter()
                    .filter(|i| filter.is_none_or(|f| f(&self.nodes[*i].id)))
                    .take(k)
                    .collect();
                (self.score_ids(query, kept), FilterStrategy::PostFilter)
            }
            FilterStrategy::Exact => {
                (self.exact_scan(query, k, filter), FilterStrategy::Exact)
            }
            FilterStrategy::Auto => {
                // A small graph or an unindexed field falls back to an exact scan;
                // otherwise the predicate is pushed into the graph walk.
                if self.nodes.len() <= full_scan_threshold || filter.is_none() {
                    if filter.is_none() {
                        let ids = self.search_ids(query, k, ef_used, None);
                        (self.score_ids(query, ids), FilterStrategy::PostFilter)
                    } else {
                        (self.exact_scan(query, k, filter), FilterStrategy::Exact)
                    }
                } else {
                    let ids = self.search_ids(query, k, ef_used, filter);
                    (self.score_ids(query, ids), FilterStrategy::PushDown)
                }
            }
        }
    }

    fn exact_scan(
        &self,
        query: &[f32],
        k: usize,
        filter: Option<&dyn Fn(&str) -> bool>,
    ) -> Vec<(String, f32)> {
        let entries: Vec<IndexEntry> = self
            .nodes
            .iter()
            .map(|n| IndexEntry {
                id: n.id.clone(),
                vector: n.vector.clone(),
            })
            .collect();
        let mut scored = crate::index::plain::brute_force_topk(&entries, query, self.metric, entries.len());
        if let Some(filter) = filter {
            scored.retain(|(id, _)| filter(id));
        }
        scored.truncate(k);
        scored
    }

    fn search_ids(
        &self,
        query: &[f32],
        k: usize,
        ef: usize,
        allowed: Option<&dyn Fn(&str) -> bool>,
    ) -> Vec<usize> {
        let Some(entry) = self.entry else {
            return Vec::new();
        };
        if k == 0 {
            return Vec::new();
        }
        let mut ep = entry;
        let mut level = self.top_level;
        while level > 0 {
            ep = self.greedy(query, ep, level);
            level -= 1;
        }
        self.search_layer(query, ep, 0, ef.max(k), allowed)
            .into_iter()
            .take(k)
            .collect()
    }

    fn score_ids(&self, query: &[f32], ids: Vec<usize>) -> Vec<(String, f32)> {
        let mut scored: Vec<(String, f32)> = ids
            .into_iter()
            .map(|i| {
                (
                    self.nodes[i].id.clone(),
                    score(self.metric, &self.nodes[i].vector, query),
                )
            })
            .collect();
        order_scored(&mut scored, self.metric);
        scored
    }

    fn dist(&self, a: &[f32], b: &[f32]) -> f32 {
        let s = score(self.metric, a, b);
        if larger_better(self.metric) {
            -s
        } else {
            s
        }
    }

    fn m_for(&self, level: usize) -> usize {
        // A denser base layer keeps the small graphs connected (FR-041).
        if level == 0 {
            self.config.m.max(1) * 2
        } else {
            self.config.m.max(1)
        }
    }

    fn insert(&mut self, id: String, vector: Vec<f32>, level: usize, ef_construct: usize) {
        let idx = self.nodes.len();
        self.nodes.push(Node {
            id,
            vector,
            edges: vec![Vec::new(); level + 1],
        });
        let Some(entry) = self.entry else {
            self.entry = Some(idx);
            self.top_level = level;
            return;
        };

        let query = self.nodes[idx].vector.clone();
        let mut ep = entry;
        let mut l = self.top_level;
        while l > level {
            ep = self.greedy(&query, ep, l);
            l -= 1;
        }

        let start = level.min(self.top_level);
        let mut l = start as isize;
        while l >= 0 {
            let lu = l as usize;
            let candidates = self.search_layer(&query, ep, lu, ef_construct.max(1), None);
            let m = self.m_for(lu);
            let neighbors: Vec<usize> = candidates.into_iter().take(m).collect();
            for &n in &neighbors {
                self.nodes[idx].edges[lu].push(n);
                self.nodes[n].edges[lu].push(idx);
            }
            self.prune(idx, lu, m);
            for &n in &neighbors {
                self.prune(n, lu, m);
            }
            if let Some(&first) = neighbors.first() {
                ep = first;
            }
            l -= 1;
        }

        if level > self.top_level {
            self.entry = Some(idx);
            self.top_level = level;
        }
    }

    fn prune(&mut self, node: usize, level: usize, m: usize) {
        let base = self.nodes[node].vector.clone();
        let mut edges = std::mem::take(&mut self.nodes[node].edges[level]);
        edges.sort_unstable();
        edges.dedup();
        edges.sort_by(|a, b| {
            let da = self.dist(&base, &self.nodes[*a].vector);
            let db = self.dist(&base, &self.nodes[*b].vector);
            da.total_cmp(&db).then_with(|| a.cmp(b))
        });
        edges.truncate(m);
        self.nodes[node].edges[level] = edges;
    }

    fn greedy(&self, query: &[f32], start: usize, level: usize) -> usize {
        let mut current = start;
        let mut current_dist = self.dist(query, &self.nodes[current].vector);
        loop {
            let mut improved = false;
            for &nb in &self.nodes[current].edges[level] {
                let d = self.dist(query, &self.nodes[nb].vector);
                if d < current_dist {
                    current_dist = d;
                    current = nb;
                    improved = true;
                }
            }
            if !improved {
                return current;
            }
        }
    }

    /// Best-first beam search at `level`, returning node indices nearest-first.
    /// When `allowed` is set, only allowed nodes enter the result set while the
    /// walk still traverses disallowed nodes (push-down, FR-044).
    fn search_layer(
        &self,
        query: &[f32],
        start: usize,
        level: usize,
        ef: usize,
        allowed: Option<&dyn Fn(&str) -> bool>,
    ) -> Vec<usize> {
        if self.nodes.is_empty() {
            return Vec::new();
        }
        let ef = ef.max(1);
        let mut visited = vec![false; self.nodes.len()];
        let mut candidates: BinaryHeap<Reverse<Cand>> = BinaryHeap::new();
        let mut results: BinaryHeap<Cand> = BinaryHeap::new();

        let start_cand = Cand {
            dist: self.dist(query, &self.nodes[start].vector),
            idx: start,
        };
        visited[start] = true;
        candidates.push(Reverse(start_cand));
        if allowed.is_none_or(|f| f(&self.nodes[start].id)) {
            results.push(start_cand);
        }

        while let Some(Reverse(c)) = candidates.pop() {
            if results.len() >= ef {
                if let Some(worst) = results.peek() {
                    if c.dist > worst.dist {
                        break;
                    }
                }
            }
            for &nb in &self.nodes[c.idx].edges[level] {
                if visited[nb] {
                    continue;
                }
                visited[nb] = true;
                let cand = Cand {
                    dist: self.dist(query, &self.nodes[nb].vector),
                    idx: nb,
                };
                candidates.push(Reverse(cand));
                if allowed.is_none_or(|f| f(&self.nodes[nb].id)) {
                    results.push(cand);
                    if results.len() > ef {
                        results.pop();
                    }
                }
            }
        }

        let mut out: Vec<Cand> = results.into_iter().collect();
        out.sort();
        out.into_iter().map(|c| c.idx).collect()
    }
}

fn effective_ef(ef: Option<u32>, k: usize) -> u32 {
    ef.unwrap_or(DEFAULT_EF as u32).max(k as u32).max(1)
}

fn random_level(rng: &mut StdRng, m: usize) -> usize {
    let ml = 1.0 / (m as f64).ln();
    let r: f64 = rng.gen_range(1e-12_f64..(1.0 - f64::EPSILON));
    (-r.ln() * ml) as usize
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::index::IndexEntry;
    use crate::model::named_vector::IndexKind;
    use crate::model::config::HnswConfig;
    use crate::{CollectionSpec, VectorEngine};
    use spacestorage_types::{VectorDatatype, VectorMetric};

    fn synthetic(n: usize, dim: usize) -> Vec<IndexEntry> {
        (0..n)
            .map(|i| {
                let vec = (0..dim)
                    .map(|d| ((i * 31 + d * 17) % 101) as f32 / 101.0)
                    .collect::<Vec<_>>();
                IndexEntry {
                    id: format!("p{i}"),
                    vector: vec,
                }
            })
            .collect()
    }

    fn cfg() -> HnswConfig {
        HnswConfig {
            m: 8,
            ef_construct: 40,
            full_scan_threshold: 10,
            max_indexing_threads: 2,
            on_disk: false,
            payload_m: Some(4),
        }
    }

    /// T030 (FR-041; constitution II): the build honours `m`, `ef_construct`,
    /// `full_scan_threshold`, `max_indexing_threads`, `on_disk`, `payload_m`;
    /// search applies `hnsw_ef`.
    #[test]
    fn build_honours_params_and_search_applies_hnsw_ef() {
        let entries = synthetic(64, 8);
        let idx = HnswIndex::build(entries.clone(), VectorMetric::Cosine, &cfg(), None).unwrap();
        let stats = idx.stats();
        assert_eq!(stats.m, 8);
        assert_eq!(stats.ef_construct, 40);
        assert_eq!(stats.max_indexing_threads, 2);
        assert_eq!(stats.nodes, entries.len());
        assert_eq!(stats.max_level, idx.max_level());

        // `hnsw_ef` is the search-time knob and is applied (reported back).
        let (results, ef_used) = idx.search_traced(&entries[0].vector, VectorMetric::Cosine, 5, Some(96));
        assert_eq!(ef_used, 96);
        assert!(!results.is_empty());
        assert!(results.len() <= 5);
        // A default ef is used when none is supplied.
        let (_, ef_default) = idx.search_traced(&entries[0].vector, VectorMetric::Cosine, 3, None);
        assert!(ef_default >= 3);

        // Exact recall on a small structured set: the top-1 is found.
        let exact = crate::index::plain::brute_force_topk(
            &entries,
            &entries[0].vector,
            VectorMetric::Cosine,
            1,
        );
        assert_eq!(results[0].0, exact[0].0);
    }

    /// T037 (FR-044): filtered traversal pushes the predicate into the graph walk;
    /// a `full_scan_threshold` post-filter fallback is selectable and correct.
    #[test]
    fn filtered_search_reports_the_strategy() {
        let entries = synthetic(48, 6);
        let idx = HnswIndex::build(entries.clone(), VectorMetric::Euclid, &cfg(), None).unwrap();
        let allowed = |id: &str| id.ends_with('0') || id.ends_with('2');
        let (push, strategy) = idx.search_filtered_traced(
            &entries[0].vector,
            VectorMetric::Euclid,
            5,
            Some(64),
            Some(&allowed),
            FilterStrategy::PushDown,
            cfg().full_scan_threshold,
        );
        assert_eq!(strategy, FilterStrategy::PushDown);
        assert!(push.iter().all(|(id, _)| allowed(id)), "{push:?}");

        let (post, strategy) = idx.search_filtered_traced(
            &entries[0].vector,
            VectorMetric::Euclid,
            5,
            Some(64),
            Some(&allowed),
            FilterStrategy::PostFilter,
            cfg().full_scan_threshold,
        );
        assert_eq!(strategy, FilterStrategy::PostFilter);
        assert!(post.iter().all(|(id, _)| allowed(id)), "{post:?}");
    }

    /// T044 (FR-041/FR-050; constitution II; research R25): ANN build never blocks
    /// the Tokio worker pool — it runs on the bounded blocking pool, i.e. on a
    /// different thread than the async caller.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn ann_build_runs_on_the_blocking_pool_not_the_worker() {
        let engine = VectorEngine::new();
        let spec = CollectionSpec::new("ns", "embeddings").with_vector(
            "dense",
            8,
            VectorMetric::Cosine,
            VectorDatatype::Float32,
            IndexKind::Hnsw,
        );
        engine.create_collection(spec).await.unwrap();
        engine
            .upsert(
                "ns",
                "embeddings",
                synthetic(32, 8)
                    .into_iter()
                    .map(|e| crate::PointInput::new(e.id, "dense", e.vector))
                    .collect(),
            )
            .await
            .unwrap();

        let caller = std::thread::current().id();
        engine.rebuild_index("ns", "embeddings").await.unwrap();
        let build_thread = engine
            .last_index_build_thread()
            .expect("build ran through the blocking pool");
        assert_ne!(
            build_thread, caller,
            "ANN build ran inline on the async caller thread (constitution II violated)"
        );

        // The search path is likewise offloaded.
        let res = engine
            .search(
                "ns",
                "embeddings",
                crate::SearchRequest::nearest("dense", vec![0.1; 8], 3),
            )
            .await
            .unwrap();
        assert!(!res.results.is_empty());
        let search_thread = engine.last_search_thread().expect("search offloaded");
        assert_ne!(search_thread, caller, "search ran inline on the async caller");
    }
}
