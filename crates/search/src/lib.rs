//! `spacestorage-search` — the engine behind the one `handler-elasticsearch`
//! surface (`023` plan §Increment 1).
//!
//! Module map (each module owns one concern; no parallel type hierarchy):
//!
//! | Module | Owns |
//! |---|---|
//! | [`mapping`] | field types, mappers, dynamic mapping, additive update validation |
//! | [`analysis`] | tokens, char filters, tokenizers, token filters, analyzer registry |
//! | [`seg`] | `SGF1` footer over `SSB1` blocks: terms, postings, doc values, stored, norms, live |
//! | [`store`] | shard layout, manifest, WAL transaction payloads, recovery, blocking seam, snapshot files |
//! | [`query`] | the one typed `QueryAst` and its executor, scoring, collection |
//! | [`aggs`] | aggregation registry and bucket/metric/pipeline analysis |
//! | [`index`] | index/shard lifecycle, document CRUD, bulk, refresh, flush, scroll/PIT contexts, slow log |
//! | [`sql`] | SQL and PPL front ends lowering onto the one query plan |
//! | [`ingest`] | ingest pipelines, processors, pipeline CRUD and `_simulate` |
//! | [`pipeline`] | search pipelines and hybrid score normalization |
//! | [`transform`] | index transforms and their durable rows |
//! | [`lifecycle`] | data streams, rollover, ISM/ILM policies and the single lifecycle executor |
//! | [`timeseries`] | the TSDS projection over the `021` time-series engine |
//! | [`vector`] | the `knn_vector`/`dense_vector` projection over the `020` engine |
//! | [`cluster`] | cluster/node/`_cat`/task/security services derived from the engine's real state |
//! | [`federation`] | cross-cluster search and replication over the `012` internode seam |
//! | [`script`] | script compilation, `params` binding and the bounded evaluator |
//! | [`breaker`] | circuit breakers for search-time allocations |
//! | [`compat`] | advertised band, header set, vendor media types |
//! | [`perf_corpus`] | the deterministic `os_perf_v1` corpus |
//! | [`capability`] | the compiled capability-matrix source table |
//! | [`error`] | the refusal taxonomy: one named error per failure |
//!
//! The engine is a library inside the single `spacestoraged` process
//! (constitution III). It adds no process, no second handler name and no second
//! block format.

use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

pub mod aggs;
pub mod analysis;
mod catalog_projection;
pub mod breaker;
pub mod capability;
pub mod cluster;
pub mod security;
pub mod compat;
pub mod error;
pub mod federation;
pub mod index;
pub mod ingest;
pub mod lifecycle;
pub mod mapping;
pub mod perf_corpus;
pub mod pipeline;
pub mod query;
pub mod script;
pub mod seg;
pub mod sql;
pub mod store;
pub mod timeseries;
pub mod transform;
pub mod vector;

pub use compat::VersionBand;
pub use error::SearchError;
pub use spacestorage_storage::SyncMode;

/// Breaker budgets (bytes) reserved before an allocation (`023` R7, `AD-11`).
///
/// Phase 1 only carries the declared configuration; the breakers that consume
/// it land with Increment 3 (`T094`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct BreakerBudgets {
    /// `indices.breaker.fielddata.limit`.
    pub field_data: usize,
    /// `indices.breaker.request.limit`.
    pub request: usize,
    /// `network.breaker.inflight_requests.limit`.
    pub in_flight_requests: usize,
}

impl Default for BreakerBudgets {
    fn default() -> Self {
        Self {
            field_data: 40 * 1024 * 1024 * 1024,
            request: 60 * 1024 * 1024 * 1024,
            in_flight_requests: 100 * 1024 * 1024 * 1024,
        }
    }
}

/// Everything the engine needs from the node that owns it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SearchOptions {
    /// `<storage.data_dir>`: search content lives under
    /// `<index_root>/ns/<namespace>/<container>/search/…`
    /// (`contracts/persistence-v1.md` §1).
    pub index_root: PathBuf,
    /// Default `index.refresh_interval` (`1s`; `-1` disables and is represented
    /// as `None`).
    pub refresh_interval: Option<Duration>,
    /// Default `index.number_of_shards`. Increment 1 supports exactly 1.
    pub number_of_shards: u32,
    /// Default `index.number_of_replicas` (accepted; yellow until allocation).
    pub number_of_replicas: u32,
    /// `index.max_result_window` (`from + size` ceiling).
    pub max_result_window: usize,
    /// Request/field-data breaker budgets.
    pub breaker_budgets: BreakerBudgets,
    /// `search.max_buckets`: the most buckets one aggregation request may
    /// create before it is refused with `too_many_buckets_exception`
    /// (`FR-OS-710`).
    pub max_buckets: usize,
    /// `search.max_open_scroll_context`: the most scroll/PIT contexts one node
    /// may hold before an open is refused with `too_many_scroll_contexts`
    /// (`FR-OS-604`). The default is the documented `500`.
    pub max_open_scroll_context: usize,
    /// The advertised OpenSearch version band.
    pub version_band: VersionBand,
}

impl Default for SearchOptions {
    fn default() -> Self {
        Self {
            index_root: PathBuf::from("data"),
            refresh_interval: Some(Duration::from_millis(1000)),
            number_of_shards: 1,
            number_of_replicas: 0,
            max_result_window: 10_000,
            breaker_budgets: BreakerBudgets::default(),
            max_buckets: aggs::registry::DEFAULT_MAX_BUCKETS,
            max_open_scroll_context: 500,
            version_band: VersionBand::default(),
        }
    }
}

impl SearchOptions {
    /// Options rooted at a storage data dir with every other value defaulted.
    pub fn rooted_at(index_root: impl Into<PathBuf>) -> Self {
        Self {
            index_root: index_root.into(),
            ..Self::default()
        }
    }
}

/// The engine handle. Increment 1 establishes the handle and its configuration;
/// the index/shard state it will own is added by the later pipeline steps.
#[derive(Debug, Clone)]
pub struct SearchEngine {
    options: SearchOptions,
}

impl SearchEngine {
    /// Build an engine with the given options. No IO happens here.
    pub fn new(options: SearchOptions) -> Self {
        Self { options }
    }

    /// The options this engine was built with.
    pub fn options(&self) -> &SearchOptions {
        &self.options
    }

    /// The advertised version band for the info route.
    pub fn version_band(&self) -> &VersionBand {
        &self.options.version_band
    }

    /// Share the engine between the node and the port handler.
    pub fn into_shared(self) -> SharedSearchEngine {
        Arc::new(self)
    }
}

/// The engine as held by the node and the port handler.
pub type SharedSearchEngine = Arc<SearchEngine>;

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn engine_keeps_its_options_and_reports_the_configured_band() {
        let options = SearchOptions {
            index_root: PathBuf::from("/var/lib/spacestorage"),
            number_of_shards: 1,
            version_band: VersionBand::new("elasticsearch", "8.15.0"),
            ..SearchOptions::default()
        };
        let engine = SearchEngine::new(options.clone());
        assert_eq!(engine.options(), &options);
        assert_eq!(engine.version_band().number, "8.15.0");

        let shared = engine.into_shared();
        assert_eq!(shared.options().number_of_shards, 1);
        assert_eq!(
            Arc::strong_count(&shared),
            1,
            "the handle is Arc-shared, not copied"
        );
    }

    #[test]
    fn default_options_match_the_increment_1_envelope() {
        let options = SearchOptions::default();
        assert_eq!(options.number_of_shards, 1);
        assert_eq!(options.number_of_replicas, 0);
        assert_eq!(options.max_result_window, 10_000);
        assert_eq!(options.refresh_interval, Some(Duration::from_millis(1000)));
        assert!(options.version_band.is_valid());
    }
}
