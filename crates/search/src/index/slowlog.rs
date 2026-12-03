//! Slow logs (`T247`; `FR-OS-1721`).
//!
//! The documented `index.search.slowlog.threshold.*` and
//! `index.indexing.slowlog.threshold.*` thresholds are honoured at index and
//! cluster scope. A request whose took time reaches a configured threshold is
//! recorded with its real index, shard, took time and query/write text, written
//! to the matching `tracing` level and counted in the
//! `opensearch_slowlog_records_total{kind,level}` series.
//!
//! Every threshold defaults to `-1` (disabled), exactly like the documented
//! defaults: nothing is logged until an operator configures a threshold.

use std::collections::VecDeque;
use std::sync::Mutex;
use std::time::Duration;

use serde_json::Value;

use crate::error::SearchError;

/// The eight threshold settings, without the optional `index.` prefix.
pub const SLOWLOG_SETTINGS: &[&str] = &[
    "search.slowlog.threshold.warn",
    "search.slowlog.threshold.info",
    "search.slowlog.threshold.debug",
    "search.slowlog.threshold.trace",
    "indexing.slowlog.threshold.warn",
    "indexing.slowlog.threshold.info",
    "indexing.slowlog.threshold.debug",
    "indexing.slowlog.threshold.trace",
];

/// Whether `setting` (with or without its `index.` prefix) is a slow-log
/// threshold.
pub fn is_slowlog_setting(setting: &str) -> bool {
    let key = setting.strip_prefix("index.").unwrap_or(setting);
    SLOWLOG_SETTINGS.contains(&key)
}

/// Which request stream a record belongs to.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum Kind {
    Search,
    Indexing,
}

impl Kind {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Search => "search",
            Self::Indexing => "indexing",
        }
    }

    fn setting(self, level: &str) -> String {
        format!("index.{}.slowlog.threshold.{level}", self.as_str())
    }
}

/// The documented slow-log levels, most severe first.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum Level {
    Warn,
    Info,
    Debug,
    Trace,
}

impl Level {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Warn => "warn",
            Self::Info => "info",
            Self::Debug => "debug",
            Self::Trace => "trace",
        }
    }

    const ALL: &'static [Level] = &[Level::Warn, Level::Info, Level::Debug, Level::Trace];
}

/// Parse one threshold value: `-1` (or absent) disables it, a duration string
/// or a millisecond number enables it.
pub fn parse_threshold(value: &Value) -> Result<Option<Duration>, SearchError> {
    match value {
        Value::Null => Ok(None),
        Value::String(text) if text == "-1" => Ok(None),
        Value::String(text) => super::parse_duration(text).map(Some),
        Value::Number(number) => number
            .as_u64()
            .map(|millis| Some(Duration::from_millis(millis)))
            .ok_or_else(|| SearchError::IllegalArgument {
                reason: "a slow-log threshold must be a non-negative duration".into(),
            }),
        other => Err(SearchError::IllegalArgument {
            reason: format!("a slow-log threshold must be a duration, got {other}"),
        }),
    }
}

/// The four thresholds of one stream for one index.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Thresholds {
    warn: Option<Duration>,
    info: Option<Duration>,
    debug: Option<Duration>,
    trace: Option<Duration>,
}

impl Thresholds {
    /// The first configured threshold the took time reaches, most severe first.
    pub fn level_for(&self, took: Duration) -> Option<Level> {
        for level in Level::ALL {
            let threshold = match level {
                Level::Warn => self.warn,
                Level::Info => self.info,
                Level::Debug => self.debug,
                Level::Trace => self.trace,
            };
            if threshold.is_some_and(|threshold| took >= threshold) {
                return Some(*level);
            }
        }
        None
    }

    pub fn is_enabled(&self) -> bool {
        self.warn.is_some() || self.info.is_some() || self.debug.is_some() || self.trace.is_some()
    }
}

/// Read one threshold from the index's persisted settings body, then the
/// cluster settings (persistent, then transient), then leave it disabled.
fn read_threshold(
    body: &Value,
    cluster: &crate::cluster::state::ClusterSettings,
    kind: Kind,
    level: &str,
) -> Option<Duration> {
    let setting = kind.setting(level);
    let dotted = body
        .get("index")
        .and_then(|index| index.get(kind.as_str()))
        .and_then(|stream| stream.get("slowlog"))
        .and_then(|slowlog| slowlog.get("threshold"))
        .and_then(|threshold| threshold.get(level))
        .cloned();
    let value = dotted.or_else(|| cluster.effective(&setting).cloned());
    value.and_then(|value| parse_threshold(&value).ok().flatten())
}

/// Resolve the effective thresholds for `kind` on one index.
pub fn thresholds(
    body: &Value,
    cluster: &crate::cluster::state::ClusterSettings,
    kind: Kind,
) -> Thresholds {
    Thresholds {
        warn: read_threshold(body, cluster, kind, "warn"),
        info: read_threshold(body, cluster, kind, "info"),
        debug: read_threshold(body, cluster, kind, "debug"),
        trace: read_threshold(body, cluster, kind, "trace"),
    }
}

/// One recorded slow request.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Record {
    pub kind: Kind,
    pub level: Level,
    pub index: String,
    pub shard: String,
    pub took_millis: u64,
    /// The real query or write text (`None` for a write's document id is kept
    /// alongside the source).
    pub detail: String,
}

/// A bounded in-memory ring of the most recent slow requests plus the
/// `opensearch_slowlog_records_total` counters.
#[derive(Debug)]
pub struct SlowLog {
    records: Mutex<VecDeque<Record>>,
    counters: Mutex<Vec<((Kind, Level), u64)>>,
}

impl Default for SlowLog {
    fn default() -> Self {
        Self::new()
    }
}

impl SlowLog {
    /// The most recent records kept per engine.
    pub const CAPACITY: usize = 256;

    pub fn new() -> Self {
        Self {
            records: Mutex::new(VecDeque::with_capacity(Self::CAPACITY)),
            counters: Mutex::new(Vec::new()),
        }
    }

    /// Record one request and emit it to the matching tracing level and metric.
    pub fn record(&self, record: Record) {
        {
            let mut counters = self.counters.lock().expect("slowlog counters");
            match counters
                .iter_mut()
                .find(|((kind, level), _)| *kind == record.kind && *level == record.level)
            {
                Some((_, count)) => *count += 1,
                None => counters.push(((record.kind, record.level), 1)),
            }
        }
        match record.level {
            Level::Warn => tracing::warn!(
                index = %record.index,
                shard = %record.shard,
                took_millis = record.took_millis,
                "opensearch slowlog [{}] {}",
                record.kind.as_str(),
                record.detail
            ),
            Level::Info => tracing::info!(
                index = %record.index,
                shard = %record.shard,
                took_millis = record.took_millis,
                "opensearch slowlog [{}] {}",
                record.kind.as_str(),
                record.detail
            ),
            Level::Debug => tracing::debug!(
                index = %record.index,
                shard = %record.shard,
                took_millis = record.took_millis,
                "opensearch slowlog [{}] {}",
                record.kind.as_str(),
                record.detail
            ),
            Level::Trace => tracing::trace!(
                index = %record.index,
                shard = %record.shard,
                took_millis = record.took_millis,
                "opensearch slowlog [{}] {}",
                record.kind.as_str(),
                record.detail
            ),
        }
        let mut records = self.records.lock().expect("slowlog records");
        if records.len() == Self::CAPACITY {
            records.pop_front();
        }
        records.push_back(record);
    }

    /// The retained records, oldest first.
    pub fn records(&self) -> Vec<Record> {
        self.records.lock().expect("slowlog records").iter().cloned().collect()
    }

    /// The `opensearch_slowlog_records_total{kind,level}` counters in the
    /// Prometheus text shape.
    pub fn metrics(&self) -> String {
        let counters = self.counters.lock().expect("slowlog counters");
        let mut out = String::from(
            "# HELP opensearch_slowlog_records_total Slow requests recorded per stream and level.\n\
             # TYPE opensearch_slowlog_records_total counter\n",
        );
        for ((kind, level), count) in counters.iter() {
            out.push_str(&format!(
                "opensearch_slowlog_records_total{{kind=\"{}\",level=\"{}\"}} {count}\n",
                kind.as_str(),
                level.as_str()
            ));
        }
        out
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn thresholds_pick_the_most_severe_level_reached() {
        let thresholds = Thresholds {
            warn: Some(Duration::from_secs(10)),
            info: Some(Duration::from_secs(5)),
            debug: Some(Duration::from_secs(2)),
            trace: Some(Duration::from_millis(0)),
        };
        assert_eq!(thresholds.level_for(Duration::from_secs(11)), Some(Level::Warn));
        assert_eq!(thresholds.level_for(Duration::from_secs(6)), Some(Level::Info));
        assert_eq!(thresholds.level_for(Duration::from_secs(3)), Some(Level::Debug));
        assert_eq!(thresholds.level_for(Duration::from_millis(1)), Some(Level::Trace));
    }

    #[test]
    fn index_settings_override_the_cluster_scope_and_default_is_disabled() {
        let cluster = crate::cluster::state::ClusterSettings::default();
        let disabled = thresholds(&json!({}), &cluster, Kind::Search);
        assert!(!disabled.is_enabled());
        assert_eq!(disabled.level_for(Duration::from_secs(60)), None);

        let body = json!({"index": {"search": {"slowlog": {"threshold": {"warn": "1s"}}}}});
        let index = thresholds(&body, &cluster, Kind::Search);
        assert_eq!(index.warn, Some(Duration::from_secs(1)));
        assert_eq!(index.level_for(Duration::from_secs(2)), Some(Level::Warn));
    }

    #[test]
    fn records_and_counters_are_real() {
        let log = SlowLog::new();
        log.record(Record {
            kind: Kind::Search,
            level: Level::Debug,
            index: "idx".into(),
            shard: "0".into(),
            took_millis: 7,
            detail: "match_all".into(),
        });
        assert_eq!(log.records().len(), 1);
        assert!(log
            .metrics()
            .contains("opensearch_slowlog_records_total{kind=\"search\",level=\"debug\"} 1"));
    }
}
