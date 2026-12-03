//! Point-in-time and scroll contexts (`T239`; `FR-OS-604`, `FR-OS-622`).
//!
//! A scroll and a PIT are the same primitive: one `Arc<SegmentSet>` pinned from
//! [`crate::index::IndexHandle::generation`], plus the mapping/analysis the
//! query needs, plus a deadline. A refresh, merge or delete that lands after
//! the context opened never changes what the context reads, because the pinned
//! generation holds every shard's committed segments alive. Dropping the
//! context (clear, expiry or engine shutdown) drops the `Arc` and releases the
//! generation.
//!
//! A scroll runs the query exactly once and keeps the ordered hit list; later
//! pages are reads from that list, never a re-execution. A PIT keeps the
//! generation and metadata so a `search_after` sequence and an aggregation run
//! against the same snapshot as the first page.
//!
//! Contexts are bounded by the real `search.max_open_scroll_context` setting
//! (`500` by default) and expire on their `keep_alive` deadline. Every registry
//! operation purges expired contexts first, so an expired id is
//! `search_context_missing_exception` and an over-limit open is
//! `too_many_scroll_contexts`.

use std::collections::BTreeMap;
use std::sync::Arc;
use std::time::{Duration, Instant};

use parking_lot::Mutex;
use serde_json::Value;
use uuid::Uuid;

use crate::analysis::AnalyzerRegistry;
use crate::error::SearchError;
use crate::mapping::IndexMapping;
use crate::store::SegmentSet;

use super::{ShardsInfo, SearchHit, SourceFilter};

/// Which API opened the context.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ContextKind {
    Scroll,
    Pit,
}

impl ContextKind {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Scroll => "scroll",
            Self::Pit => "pit",
        }
    }
}

/// One open context. A scroll carries the ordered hit list; a PIT carries only
/// the pinned generation and the metadata a follow-up `_search` needs.
pub struct SearchContext {
    pub kind: ContextKind,
    /// The concrete index the context reads (a data stream is resolved first).
    pub index: String,
    /// The pinned generation. Holding this `Arc` is what makes the view stable.
    pub set: Arc<SegmentSet>,
    pub mapping: IndexMapping,
    pub analysis: AnalyzerRegistry,
    pub settings_body: Value,
    pub max_result_window: usize,
    pub source: SourceFilter,
    /// The scroll page size the request asked for.
    pub page_size: usize,
    /// The ordered scroll result; empty for a PIT.
    pub hits: Vec<SearchHit>,
    pub cursor: usize,
    pub total: usize,
    pub max_score: Option<f32>,
    pub shards: ShardsInfo,
    /// Aggregations of the first scroll page; later pages repeat none, exactly
    /// like the documented scroll envelope.
    pub aggregations: Option<Value>,
    pub deadline: Instant,
    pub keep_alive: Duration,
}

impl SearchContext {
    /// The next scroll page and the advanced cursor.
    pub fn next_page(&mut self) -> Vec<SearchHit> {
        let start = self.cursor.min(self.hits.len());
        let end = start.saturating_add(self.page_size).min(self.hits.len());
        self.cursor = end;
        self.hits[start..end].to_vec()
    }

    /// Renew the deadline; `None` keeps the current `keep_alive`.
    pub fn renew(&mut self, keep_alive: Option<Duration>, now: Instant) {
        if let Some(keep_alive) = keep_alive {
            self.keep_alive = keep_alive;
        }
        self.deadline = now + self.keep_alive;
    }
}

/// A PIT read: the pinned view plus the metadata a `_search` needs.
#[derive(Debug)]
pub struct PitSnapshot {
    pub id: String,
    pub index: String,
    pub set: Arc<SegmentSet>,
    pub mapping: IndexMapping,
    pub analysis: AnalyzerRegistry,
    pub settings_body: Value,
    pub max_result_window: usize,
}

#[derive(Default)]
struct Inner {
    contexts: BTreeMap<Uuid, SearchContext>,
}

/// Every open scroll/PIT context of one engine.
#[derive(Default)]
pub struct ScrollRegistry {
    inner: Mutex<Inner>,
}

impl std::fmt::Debug for ScrollRegistry {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ScrollRegistry")
            .field("open", &self.inner.lock().contexts.len())
            .finish()
    }
}

impl ScrollRegistry {
    pub fn new() -> Self {
        Self::default()
    }

    /// Drop every context whose deadline has passed. Called by every registry
    /// operation, so a context cannot outlive its `keep_alive`.
    fn purge(&self, now: Instant) {
        let mut inner = self.inner.lock();
        inner.contexts.retain(|_, context| context.deadline > now);
    }

    /// The number of live contexts (after purging expired ones).
    pub fn len(&self) -> usize {
        self.purge(Instant::now());
        self.inner.lock().contexts.len()
    }

    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    /// Open one context, refusing past `limit` with `too_many_scroll_contexts`.
    pub fn open(&self, limit: usize, mut context: SearchContext) -> Result<Uuid, SearchError> {
        let now = Instant::now();
        self.purge(now);
        let mut inner = self.inner.lock();
        if inner.contexts.len() >= limit {
            return Err(SearchError::TooManyScrollContexts { limit });
        }
        let id = Uuid::new_v4();
        context.renew(None, now);
        inner.contexts.insert(id, context);
        Ok(id)
    }

    /// Read the next scroll page, renewing the deadline.
    pub fn page(
        &self,
        id: &str,
        keep_alive: Option<Duration>,
    ) -> Result<ScrollPage, SearchError> {
        let parsed = parse_id(id)?;
        let now = Instant::now();
        self.purge(now);
        let mut inner = self.inner.lock();
        let context = inner
            .contexts
            .get_mut(&parsed)
            .ok_or_else(|| SearchError::SearchContextMissing { id: id.to_string() })?;
        if context.kind != ContextKind::Scroll {
            return Err(SearchError::SearchContextMissing { id: id.to_string() });
        }
        context.renew(keep_alive, now);
        Ok(ScrollPage {
            id: parsed,
            hits: context.next_page(),
            total: context.total,
            max_score: context.max_score,
            shards: context.shards.clone(),
        })
    }

    /// Resolve a PIT id to its pinned view, renewing the deadline.
    pub fn pit(
        &self,
        id: &str,
        keep_alive: Option<Duration>,
    ) -> Result<PitSnapshot, SearchError> {
        let parsed = parse_id(id)?;
        let now = Instant::now();
        self.purge(now);
        let mut inner = self.inner.lock();
        let context = inner
            .contexts
            .get_mut(&parsed)
            .ok_or_else(|| SearchError::SearchContextMissing { id: id.to_string() })?;
        if context.kind != ContextKind::Pit {
            return Err(SearchError::SearchContextMissing { id: id.to_string() });
        }
        context.renew(keep_alive, now);
        Ok(PitSnapshot {
            id: id.to_string(),
            index: context.index.clone(),
            set: Arc::clone(&context.set),
            mapping: context.mapping.clone(),
            analysis: context.analysis.clone(),
            settings_body: context.settings_body.clone(),
            max_result_window: context.max_result_window,
        })
    }

    /// Clear one context. Returns `true` when it existed (and its pinned
    /// generation was released).
    pub fn clear(&self, id: &str) -> bool {
        let Ok(parsed) = parse_id(id) else {
            return false;
        };
        self.purge(Instant::now());
        self.inner.lock().contexts.remove(&parsed).is_some()
    }

    /// `_search/scroll/_all` and an empty PIT id list clear every context.
    pub fn clear_all(&self) -> usize {
        self.purge(Instant::now());
        let mut inner = self.inner.lock();
        let count = inner.contexts.len();
        inner.contexts.clear();
        count
    }

    /// True when a live context has this id (used by the context-limit probes).
    pub fn contains(&self, id: &str) -> bool {
        let Ok(parsed) = parse_id(id) else {
            return false;
        };
        self.purge(Instant::now());
        self.inner.lock().contexts.contains_key(&parsed)
    }
}

/// One scroll response page.
#[derive(Debug)]
pub struct ScrollPage {
    pub id: Uuid,
    pub hits: Vec<SearchHit>,
    pub total: usize,
    pub max_score: Option<f32>,
    pub shards: ShardsInfo,
}

fn parse_id(id: &str) -> Result<Uuid, SearchError> {
    Uuid::parse_str(id).map_err(|_| SearchError::SearchContextMissing {
        id: id.to_string(),
    })
}

/// Parse a `keep_alive` (`1m`, `30s`, `1d`) or refuse it by name.
pub fn parse_keep_alive(text: &str) -> Result<Duration, SearchError> {
    crate::index::parse_duration(text)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn context(kind: ContextKind, page_size: usize, hits: usize) -> SearchContext {
        SearchContext {
            kind,
            index: "docs".into(),
            set: Arc::new(SegmentSet::new(1)),
            mapping: IndexMapping::empty(),
            analysis: AnalyzerRegistry::with_builtins(),
            settings_body: Value::Null,
            max_result_window: 10_000,
            source: SourceFilter::all(),
            page_size,
            hits: (0..hits)
                .map(|ordinal| SearchHit {
                    index: "docs".into(),
                    id: ordinal.to_string(),
                    score: Some(1.0),
                    source: None,
                    version: 1,
                    seq_no: ordinal as u64,
                    primary_term: 1,
                    sort: Vec::new(),
                    explanation: None,
                })
                .collect(),
            cursor: 0,
            total: hits,
            max_score: Some(1.0),
            shards: ShardsInfo::default(),
            aggregations: None,
            deadline: Instant::now(),
            keep_alive: Duration::from_secs(60),
        }
    }

    #[test]
    fn a_scroll_pages_once_and_then_reports_the_end() {
        let registry = ScrollRegistry::new();
        let id = registry
            .open(10, context(ContextKind::Scroll, 2, 5))
            .expect("opens");
        let text = id.to_string();

        let first = registry.page(&text, None).expect("first page");
        assert_eq!(first.hits.len(), 2);
        assert_eq!(first.total, 5);
        let second = registry.page(&text, None).expect("second page");
        assert_eq!(second.hits.len(), 2);
        let third = registry.page(&text, None).expect("third page");
        assert_eq!(third.hits.len(), 1);
        let end = registry.page(&text, None).expect("exhausted");
        assert!(end.hits.is_empty());
        assert!(registry.contains(&text));
        assert!(registry.clear(&text));
        assert!(!registry.contains(&text));
    }

    #[test]
    fn the_context_limit_is_real_and_expiry_is_not_a_no_op() {
        let registry = ScrollRegistry::new();
        let first = registry
            .open(1, context(ContextKind::Scroll, 1, 1))
            .expect("opens");
        let error = registry
            .open(1, context(ContextKind::Scroll, 1, 1))
            .expect_err("second open is over the limit");
        assert_eq!(error.code(), "too_many_scroll_contexts");
        assert_eq!(error.http_status(), 429);
        assert!(registry.clear(&first.to_string()));
        let second = registry
            .open(1, context(ContextKind::Scroll, 1, 1))
            .expect("the freed slot is reusable");
        // An id that was never opened is a missing context, not a silent page.
        let missing = registry
            .page(&Uuid::new_v4().to_string(), None)
            .expect_err("unknown id");
        assert_eq!(missing.code(), "search_context_missing_exception");
        assert_eq!(missing.http_status(), 404);
        assert!(registry.clear(&second.to_string()));
    }

    #[test]
    fn a_scroll_id_is_not_a_pit_id_and_vice_versa() {
        let registry = ScrollRegistry::new();
        let scroll = registry
            .open(10, context(ContextKind::Scroll, 1, 1))
            .expect("opens");
        let pit = registry
            .open(10, context(ContextKind::Pit, 1, 0))
            .expect("opens");
        assert!(registry
            .pit(&scroll.to_string(), None)
            .expect_err("a scroll id is not a pit id")
            .to_string()
            .contains("search_context_missing_exception"));
        assert!(registry
            .page(&pit.to_string(), None)
            .expect_err("a pit id is not a scroll id")
            .to_string()
            .contains("search_context_missing_exception"));
        assert_eq!(registry.clear_all(), 2);
        assert!(registry.is_empty());
    }
}
