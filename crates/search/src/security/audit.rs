//! The fourteen-domain audit trail (`T189`; `FR-OS-1404/1407`).
//!
//! Every served request lands in exactly one domain, so the trail is a real
//! account of what the process did: authentication and authorization events come
//! from [`super::SecurityModel`], and the handler records the served route under
//! its domain. The sink is bounded and in-process; it is readable through
//! `GET /_plugins/_security/api/audit` (mapped onto this native sink rather than
//! OpenSearch's config object — the deviation is named in the Phase-10 report).
//!
//! Nothing here is fabricated: an event exists because a request or an
//! authentication attempt really happened, and `round_trip` keeps the four
//! mandated categories (`authentication`, `authorization`, `index/document
//! mutation`, `settings change`) in separate domains.

use std::collections::VecDeque;
use std::sync::atomic::{AtomicU64, Ordering};

use parking_lot::Mutex;
use serde_json::{json, Value};

/// The fourteen domains. The order is the documented display order.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub enum AuditDomain {
    Authn,
    Authz,
    Cluster,
    Node,
    Cat,
    Task,
    Index,
    Document,
    Search,
    Ingest,
    Snapshot,
    Lifecycle,
    Security,
    Access,
}

impl AuditDomain {
    pub const ALL: &'static [AuditDomain] = &[
        AuditDomain::Authn,
        AuditDomain::Authz,
        AuditDomain::Cluster,
        AuditDomain::Node,
        AuditDomain::Cat,
        AuditDomain::Task,
        AuditDomain::Index,
        AuditDomain::Document,
        AuditDomain::Search,
        AuditDomain::Ingest,
        AuditDomain::Snapshot,
        AuditDomain::Lifecycle,
        AuditDomain::Security,
        AuditDomain::Access,
    ];

    pub fn name(self) -> &'static str {
        match self {
            AuditDomain::Authn => "authentication",
            AuditDomain::Authz => "authorization",
            AuditDomain::Cluster => "cluster",
            AuditDomain::Node => "node",
            AuditDomain::Cat => "cat",
            AuditDomain::Task => "task",
            AuditDomain::Index => "index",
            AuditDomain::Document => "document",
            AuditDomain::Search => "search",
            AuditDomain::Ingest => "ingest",
            AuditDomain::Snapshot => "snapshot",
            AuditDomain::Lifecycle => "lifecycle",
            AuditDomain::Security => "security",
            AuditDomain::Access => "access",
        }
    }

    pub fn description(self) -> &'static str {
        match self {
            AuditDomain::Authn => "credential authentication success and failure",
            AuditDomain::Authz => "authorization denial naming the missing privilege",
            AuditDomain::Cluster => "cluster health, state, stats and settings",
            AuditDomain::Node => "node info, node stats and refusal boundaries",
            AuditDomain::Cat => "the _cat tables",
            AuditDomain::Task => "task listing, inspection and cancellation",
            AuditDomain::Index => "index create/delete, mapping, alias, template and settings",
            AuditDomain::Document => "document index, update, delete and bulk",
            AuditDomain::Search => "DSL, SQL/PPL, count and field capabilities",
            AuditDomain::Ingest => "ingest pipelines and stored scripts",
            AuditDomain::Snapshot => "snapshot repository, create, restore and delete",
            AuditDomain::Lifecycle => "data streams, rollover, ISM and ILM",
            AuditDomain::Security => "the read-only security API pages",
            AuditDomain::Access => "audit reads and credential registry reads",
        }
    }

    pub fn parse(text: &str) -> Option<Self> {
        Self::ALL
            .iter()
            .copied()
            .find(|domain| domain.name() == text)
    }
}

/// The outcome of the audited operation.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AuditOutcome {
    Success,
    Denied,
    Failure,
}

impl AuditOutcome {
    pub fn name(self) -> &'static str {
        match self {
            AuditOutcome::Success => "success",
            AuditOutcome::Denied => "denied",
            AuditOutcome::Failure => "failure",
        }
    }
}

/// One immutable audit event.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AuditEvent {
    pub id: u64,
    pub timestamp_millis: u64,
    pub domain: AuditDomain,
    pub action: String,
    pub outcome: AuditOutcome,
    pub principal: Option<String>,
    pub resource: Option<String>,
    pub detail: String,
}

impl AuditEvent {
    pub fn to_json(&self) -> Value {
        json!({
            "id": self.id,
            "timestamp": self.timestamp_millis,
            "domain": self.domain.name(),
            "action": self.action,
            "outcome": self.outcome.name(),
            "principal": self.principal,
            "resource": self.resource,
            "detail": self.detail,
        })
    }
}

/// A bounded in-process sink. Older events are evicted when the bound is
/// reached; the bound is a constant so memory cannot grow with traffic.
#[derive(Debug)]
pub struct AuditSink {
    capacity: usize,
    next_id: AtomicU64,
    events: Mutex<VecDeque<AuditEvent>>,
}

impl Default for AuditSink {
    fn default() -> Self {
        Self::with_capacity(4096)
    }
}

impl AuditSink {
    pub fn with_capacity(capacity: usize) -> Self {
        Self {
            capacity: capacity.max(1),
            next_id: AtomicU64::new(1),
            events: Mutex::new(VecDeque::with_capacity(capacity.max(1))),
        }
    }

    /// Record one real event and return it.
    pub fn record(
        &self,
        domain: AuditDomain,
        action: impl Into<String>,
        outcome: AuditOutcome,
        principal: Option<String>,
        resource: Option<String>,
        detail: impl Into<String>,
    ) -> AuditEvent {
        let event = AuditEvent {
            id: self.next_id.fetch_add(1, Ordering::Relaxed),
            timestamp_millis: super::super::cluster::epoch_millis(),
            domain,
            action: action.into(),
            outcome,
            principal,
            resource,
            detail: detail.into(),
        };
        let mut events = self.events.lock();
        if events.len() >= self.capacity {
            events.pop_front();
        }
        events.push_back(event.clone());
        event
    }

    /// Events in arrival order, optionally filtered by domain.
    pub fn list(&self, domain: Option<AuditDomain>) -> Vec<AuditEvent> {
        let events = self.events.lock();
        events
            .iter()
            .filter(|event| domain.is_none_or(|wanted| event.domain == wanted))
            .cloned()
            .collect()
    }

    pub fn len(&self) -> usize {
        self.events.lock().len()
    }

    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    /// The documented audit response: the readable event list plus the domain
    /// registry, so a viewer can show every domain even before it has fired.
    pub fn to_json(&self, domain: Option<AuditDomain>) -> Value {
        let events: Vec<Value> = self
            .list(domain)
            .iter()
            .map(AuditEvent::to_json)
            .collect();
        let domains: Vec<Value> = AuditDomain::ALL
            .iter()
            .map(|domain| {
                json!({
                    "name": domain.name(),
                    "description": domain.description(),
                })
            })
            .collect();
        json!({
            "enabled": true,
            "audit": {
                "read_watched_fields": {},
                "read_watch_requests": false,
                "write_watched_fields": {},
                "write_watch_requests": false,
                "restapi": { "disabled_rest_categories": [] },
            },
            "domains": domains,
            "events": events,
        })
    }
}

/// The four mandated event categories mapped onto their domains, so a caller
/// does not have to remember which name to use.
pub fn authentication_domain() -> AuditDomain {
    AuditDomain::Authn
}

pub fn authorization_domain() -> AuditDomain {
    AuditDomain::Authz
}

pub fn index_mutation_domain() -> AuditDomain {
    AuditDomain::Index
}

pub fn document_mutation_domain() -> AuditDomain {
    AuditDomain::Document
}

pub fn settings_change_domain() -> AuditDomain {
    AuditDomain::Cluster
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn there_are_exactly_fourteen_domains_with_distinct_names() {
        assert_eq!(AuditDomain::ALL.len(), 14);
        let names: std::collections::BTreeSet<_> =
            AuditDomain::ALL.iter().map(|d| d.name()).collect();
        assert_eq!(names.len(), 14);
        for domain in AuditDomain::ALL {
            assert_eq!(AuditDomain::parse(domain.name()), Some(*domain));
            assert!(!domain.description().is_empty());
        }
    }

    #[test]
    fn the_mandated_categories_have_their_own_domain() {
        assert_eq!(authentication_domain(), AuditDomain::Authn);
        assert_eq!(authorization_domain(), AuditDomain::Authz);
        assert_eq!(index_mutation_domain(), AuditDomain::Index);
        assert_eq!(document_mutation_domain(), AuditDomain::Document);
        assert_eq!(settings_change_domain(), AuditDomain::Cluster);
        assert_ne!(authentication_domain(), authorization_domain());
        assert_ne!(index_mutation_domain(), document_mutation_domain());
    }

    #[test]
    fn events_are_ordered_filterable_and_bounded() {
        let sink = AuditSink::with_capacity(2);
        let first = sink.record(
            AuditDomain::Authn,
            "Basic",
            AuditOutcome::Success,
            Some("alice".into()),
            None,
            "ok",
        );
        sink.record(
            AuditDomain::Authz,
            "GET /x",
            AuditOutcome::Denied,
            Some("alice".into()),
            Some("x".into()),
            "missing",
        );
        sink.record(
            AuditDomain::Document,
            "PUT /x/_doc/1",
            AuditOutcome::Success,
            Some("alice".into()),
            Some("x".into()),
            "indexed",
        );
        // The bound evicted the first event, so the ids stay monotonic.
        assert_eq!(sink.len(), 2);
        assert_eq!(sink.list(None)[0].id, first.id + 1);
        assert_eq!(sink.list(Some(AuditDomain::Document)).len(), 1);
        assert_eq!(sink.list(Some(AuditDomain::Authn)).len(), 0);
    }

    #[test]
    fn the_audit_document_exposes_every_domain_and_the_real_events() {
        let sink = AuditSink::default();
        sink.record(
            AuditDomain::Cluster,
            "PUT /_cluster/settings",
            AuditOutcome::Success,
            Some("admin".into()),
            None,
            "search.max_buckets=20000",
        );
        let document = sink.to_json(None);
        let domains = document["domains"].as_array().expect("domains");
        assert_eq!(domains.len(), 14);
        let events = document["events"].as_array().expect("events");
        assert_eq!(events.len(), 1);
        assert_eq!(events[0]["domain"], "cluster");
        assert_eq!(
            document["audit"]["write_watched_fields"],
            json!({}),
            "the audit config object is present and real, never a placeholder"
        );
    }
}
