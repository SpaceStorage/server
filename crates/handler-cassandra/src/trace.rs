//! Query tracing.
//!
//! A client asks for a trace by setting the `TRACING` header flag. Cassandra
//! answers with the trace session id in the response and records the session
//! and its events in `system_traces.sessions` / `system_traces.events`, which
//! `cqlsh` and drivers then query by that id.
//!
//! The store is in-memory and bounded: tracing is diagnostic, and the durable
//! SSTable machinery is not involved.

use std::collections::{BTreeMap, VecDeque};
use std::net::IpAddr;
use std::sync::Mutex;
use std::time::{Instant, SystemTime, UNIX_EPOCH};

use uuid::Uuid;

/// A finished trace session.
#[derive(Debug, Clone)]
pub struct TraceSession {
    pub session_id: Uuid,
    pub client: IpAddr,
    /// The request kind: `QUERY`, `PREPARE`, `EXECUTE` or `BATCH`.
    pub command: String,
    /// The CQL text or prepared statement description.
    pub request: String,
    pub coordinator: IpAddr,
    /// Wall-clock start, milliseconds since the Unix epoch.
    pub started_at_ms: i64,
    /// Total request duration, microseconds.
    pub duration_us: i32,
    pub parameters: BTreeMap<String, String>,
    pub events: Vec<TraceEvent>,
}

/// One event inside a trace session.
#[derive(Debug, Clone)]
pub struct TraceEvent {
    /// Timeuuid of the event.
    pub event_id: Uuid,
    /// Microseconds since the session started.
    pub source_elapsed_us: i32,
    pub activity: String,
    pub thread: String,
}

/// Collects events for one request. Cheap to create; only allocated when the
/// client actually asked for a trace.
#[derive(Debug)]
pub struct TraceCollector {
    start: Instant,
    events: Vec<TraceEvent>,
}

impl Default for TraceCollector {
    fn default() -> Self {
        Self::new()
    }
}

impl TraceCollector {
    pub fn new() -> Self {
        Self {
            start: Instant::now(),
            events: Vec::new(),
        }
    }

    /// Record one activity. `activity` is meant to be a short human-readable
    /// description such as `"Request complete"` or `"Parsing query"`.
    pub fn record(&mut self, activity: impl Into<String>) {
        let elapsed = self.start.elapsed().as_micros().min(i32::MAX as u128) as i32;
        let thread = std::thread::current()
            .name()
            .unwrap_or("space-cassandra")
            .to_string();
        self.events.push(TraceEvent {
            event_id: Uuid::now_v7(),
            source_elapsed_us: elapsed,
            activity: activity.into(),
            thread,
        });
    }

    /// Finish the trace, appending the mandatory terminal event.
    pub fn finish(
        self,
        session_id: Uuid,
        client: IpAddr,
        coordinator: IpAddr,
        command: String,
        request: String,
        parameters: BTreeMap<String, String>,
        error: Option<&str>,
    ) -> TraceSession {
        let mut collector = self;
        match error {
            Some(message) => collector.record(format!("Request failed: {message}")),
            None => collector.record("Request complete"),
        }
        let duration_us = collector.start.elapsed().as_micros().min(i32::MAX as u128) as i32;
        TraceSession {
            session_id,
            client,
            command,
            request,
            coordinator,
            started_at_ms: SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .map(|d| d.as_millis() as i64)
                .unwrap_or_default()
                - duration_us as i64 / 1000,
            duration_us,
            parameters,
            events: collector.events,
        }
    }
}

/// Bounded in-memory trace storage.
#[derive(Debug)]
pub struct TraceStore {
    sessions: Mutex<VecDeque<TraceSession>>,
    capacity: usize,
}

impl Default for TraceStore {
    fn default() -> Self {
        Self::new(1024)
    }
}

impl TraceStore {
    pub fn new(capacity: usize) -> Self {
        Self {
            sessions: Mutex::new(VecDeque::new()),
            capacity: capacity.max(1),
        }
    }

    pub fn record(&self, session: TraceSession) {
        let mut sessions = self.sessions.lock().expect("trace store");
        if sessions.len() >= self.capacity {
            sessions.pop_front();
        }
        sessions.push_back(session);
    }

    /// Every recorded session, oldest first.
    pub fn sessions(&self) -> Vec<TraceSession> {
        self.sessions.lock().expect("trace store").iter().cloned().collect()
    }

    /// One session by id.
    pub fn session(&self, session_id: Uuid) -> Option<TraceSession> {
        self.sessions
            .lock()
            .expect("trace store")
            .iter()
            .find(|session| session.session_id == session_id)
            .cloned()
    }

    pub fn len(&self) -> usize {
        self.sessions.lock().expect("trace store").len()
    }

    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn session(seed: u128) -> TraceSession {
        TraceSession {
            session_id: Uuid::from_u128(seed),
            client: "0.0.0.0".parse().expect("ip"),
            command: "QUERY".into(),
            request: format!("SELECT {seed}"),
            coordinator: "127.0.0.1".parse().expect("ip"),
            started_at_ms: seed as i64,
            duration_us: 1,
            parameters: BTreeMap::new(),
            events: vec![TraceEvent {
                event_id: Uuid::now_v7(),
                source_elapsed_us: 0,
                activity: "Request complete".into(),
                thread: "trace-test".into(),
            }],
        }
    }

    #[test]
    fn trace_store_evicts_oldest_and_never_fabricates() {
        let store = TraceStore::new(2);
        let ids: Vec<Uuid> = (1..=3).map(Uuid::from_u128).collect();
        for id in &ids {
            store.record(session(id.as_u128()));
        }

        assert_eq!(store.len(), 2);
        assert!(store.session(ids[0]).is_none(), "the oldest session is evicted");
        assert!(store.session(ids[1]).is_some(), "the middle session is intact");
        assert!(store.session(ids[2]).is_some(), "the newest session is intact");

        // An unknown id returns nothing rather than a synthesized row.
        let unknown = Uuid::from_u128(9999);
        assert!(store.session(unknown).is_none());
    }
}
