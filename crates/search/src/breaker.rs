//! Circuit breakers for search-time allocations (`T094`; `FR-OS-709`,
//! `FR-OS-1721`, `R7`).
//!
//! Three breakers mirror the documented OpenSearch set:
//!
//! * `fielddata` — memory a bucket aggregation holds while it builds buckets;
//! * `request` — the per-request working set (bucket plan + t-digest/HLL
//!   sketches);
//! * `in_flight_requests` — bytes of every request currently executing.
//!
//! Every breaker reserves **before** the allocation and releases the
//! reservation when the request finishes (the guard's `Drop`), so a budget that
//! tripped returns to its previous value instead of leaking. A trip is a
//! [`SearchError::CircuitBreaker`] mapped to HTTP `429`
//! `circuit_breaking_exception` with `Retry-After`; it is never an OOM, a panic
//! or a silent empty result.
//!
//! The budgets come from [`crate::BreakerBudgets`] (part of
//! [`crate::SearchOptions`]), so a node configures them instead of inheriting a
//! hardcoded number.

use std::sync::atomic::{AtomicUsize, Ordering};

use crate::error::SearchError;

/// One breaker: a named byte budget with an atomic current reservation.
#[derive(Debug)]
pub struct Breaker {
    name: &'static str,
    limit: usize,
    used: AtomicUsize,
}

impl Breaker {
    pub fn new(name: &'static str, limit: usize) -> Self {
        Self {
            name,
            limit,
            used: AtomicUsize::new(0),
        }
    }

    /// The documented breaker name reported in the refusal.
    pub fn name(&self) -> &'static str {
        self.name
    }

    pub fn limit(&self) -> usize {
        self.limit
    }

    pub fn used(&self) -> usize {
        self.used.load(Ordering::SeqCst)
    }

    /// Reserve `bytes`, or refuse naming this breaker when the reservation would
    /// exceed the budget. The returned guard subtracts the bytes on drop.
    pub fn reserve(&self, bytes: usize) -> Result<Reservation<'_>, SearchError> {
        let mut current = self.used.load(Ordering::SeqCst);
        loop {
            let next = current.saturating_add(bytes);
            if next > self.limit {
                return Err(SearchError::CircuitBreaker {
                    breaker: self.name.to_string(),
                    limit: self.limit,
                    estimated: next,
                });
            }
            match self.used.compare_exchange_weak(
                current,
                next,
                Ordering::SeqCst,
                Ordering::SeqCst,
            ) {
                Ok(_) => return Ok(Reservation { breaker: self, bytes }),
                Err(observed) => current = observed,
            }
        }
    }
}

/// A live reservation. Dropping it releases exactly the reserved bytes.
#[derive(Debug)]
pub struct Reservation<'a> {
    breaker: &'a Breaker,
    bytes: usize,
}

impl Reservation<'_> {
    pub fn bytes(&self) -> usize {
        self.bytes
    }
}

impl Drop for Reservation<'_> {
    fn drop(&mut self) {
        self.breaker.used.fetch_sub(self.bytes, Ordering::SeqCst);
    }
}

/// The three breakers of one engine.
#[derive(Debug)]
pub struct BreakerSet {
    field_data: Breaker,
    request: Breaker,
    in_flight_requests: Breaker,
}

/// The name the field-data breaker reports.
pub const FIELD_DATA: &str = "fielddata";
/// The name the request breaker reports.
pub const REQUEST: &str = "request";
/// The name the in-flight breaker reports.
pub const IN_FLIGHT_REQUESTS: &str = "in_flight_requests";

impl BreakerSet {
    pub fn new(budgets: crate::BreakerBudgets) -> Self {
        Self {
            field_data: Breaker::new(FIELD_DATA, budgets.field_data),
            request: Breaker::new(REQUEST, budgets.request),
            in_flight_requests: Breaker::new(IN_FLIGHT_REQUESTS, budgets.in_flight_requests),
        }
    }

    /// The breaker budgets a [`crate::SearchOptions`] carries.
    pub fn from_options(options: &crate::SearchOptions) -> Self {
        Self::new(options.breaker_budgets)
    }

    pub fn field_data(&self) -> &Breaker {
        &self.field_data
    }

    pub fn request(&self) -> &Breaker {
        &self.request
    }

    pub fn in_flight_requests(&self) -> &Breaker {
        &self.in_flight_requests
    }

    /// Reserve one request's bytes and its aggregation working set together.
    ///
    /// `body_bytes` is charged to `in_flight_requests`, `request_bytes` to
    /// `request` and `field_data_bytes` to `fielddata`. All three guards are
    /// returned so the caller drops them when the request finishes.
    pub fn reserve_search(
        &self,
        body_bytes: usize,
        request_bytes: usize,
        field_data_bytes: usize,
    ) -> Result<SearchBudget<'_>, SearchError> {
        let in_flight = self.in_flight_requests.reserve(body_bytes)?;
        let request = match self.request.reserve(request_bytes) {
            Ok(guard) => guard,
            Err(error) => {
                drop(in_flight);
                return Err(error);
            }
        };
        let field_data = match self.field_data.reserve(field_data_bytes) {
            Ok(guard) => guard,
            Err(error) => {
                drop(request);
                drop(in_flight);
                return Err(error);
            }
        };
        Ok(SearchBudget {
            _in_flight: in_flight,
            _request: request,
            _field_data: field_data,
        })
    }
}

/// The three guards of one executing search; dropping ends the request.
#[derive(Debug)]
pub struct SearchBudget<'a> {
    _in_flight: Reservation<'a>,
    _request: Reservation<'a>,
    _field_data: Reservation<'a>,
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    use crate::aggs::{aggregate, parse_aggregations};
    use crate::mapping::IndexMapping;
    use crate::query::{DocRef, Matched};
    use crate::seg::{
        DvOrd, FieldInput, LiveDocs, SegmentConfig, SegmentWriter, StoredFields, TermPostings, TypeId,
    };
    use crate::store::SegmentSet;
    use std::sync::Arc;
    use uuid::Uuid;

    fn budgets(request: usize) -> crate::BreakerBudgets {
        crate::BreakerBudgets {
            field_data: 1 << 20,
            request,
            in_flight_requests: 1 << 20,
        }
    }

    fn fixture() -> (Arc<crate::seg::SegmentReader>, IndexMapping, Vec<Matched>) {
        let index = Uuid::now_v7();
        let postings = vec![TermPostings {
            term: b"a".to_vec(),
            postings: (0..64)
                .map(|doc| crate::seg::Posting {
                    doc,
                    freq: 1,
                    positions: vec![0],
                    offsets: vec![],
                })
                .collect(),
        }];
        let ord = DvOrd::from_positions(1, &vec![Some(0); 64]).unwrap();
        let bytes = SegmentWriter::new(SegmentConfig::new(index, 0))
            .max_doc(64)
            .doc_count(64)
            .field(
                FieldInput::new("kind", TypeId::Keyword)
                    .with_terms(postings)
                    .with_dv_ord(ord),
            )
            .stored(StoredFields::new())
            .live(LiveDocs::all_live(64))
            .assemble()
            .unwrap()
            .bytes;
        let reader = Arc::new(crate::seg::SegmentReader::from_bytes(bytes).unwrap());
        let mapping = IndexMapping::from_json(&json!({"properties": {"kind": {"type": "keyword"}}}))
            .unwrap();
        let matched = (0..64)
            .map(|doc| Matched {
                doc_ref: DocRef {
                    segment: reader.segment_id(),
                    doc,
                },
                score: 1.0,
            })
            .collect();
        (reader, mapping, matched)
    }

    fn run(set: &SegmentSet, mapping: &IndexMapping, matched: &[Matched], breakers: &BreakerSet) -> Result<serde_json::Value, SearchError> {
        let aggs = parse_aggregations(
            "",
            &json!({
                "k": {"terms": {"field": "kind", "size": 32}},
                "m": {"value_count": {"field": "kind"}}
            }),
        )
        .unwrap();
        let registry = crate::analysis::AnalyzerRegistry::with_builtins();
        let budget = breakers.reserve_search(128, 4096, 4096)?;
        let out = aggregate(set, mapping, &registry, matched, &aggs, 10_000);
        drop(budget);
        out
    }

    /// T094: a real aggregation drives the request budget to its limit and the
    /// refusal names the breaker.
    #[test]
    fn a_real_aggregation_trips_the_named_request_breaker() {
        let (reader, mapping, matched) = fixture();
        let set = SegmentSet::new(1).with_segment(reader);
        let breakers = BreakerSet::new(budgets(64));
        let error = run(&set, &mapping, &matched, &breakers).unwrap_err();
        match &error {
            SearchError::CircuitBreaker { breaker, limit, .. } => {
                assert_eq!(breaker, REQUEST, "{error}");
                assert_eq!(*limit, 64);
            }
            other => panic!("expected a breaker trip, got {other}"),
        }
        assert_eq!(error.http_status(), 429);
        assert_eq!(error.code(), "circuit_breaking_exception");
    }

    /// T094: the budget is released after the request, so the next request gets
    /// the full budget again.
    #[test]
    fn the_budget_is_released_after_the_request() {
        let (reader, mapping, matched) = fixture();
        let set = SegmentSet::new(1).with_segment(reader);
        let breakers = BreakerSet::new(budgets(1 << 20));
        {
            let _budget = breakers.reserve_search(64, 4096, 4096).unwrap();
            assert_eq!(breakers.request().used(), 4096);
            assert_eq!(breakers.field_data().used(), 4096);
            assert_eq!(breakers.in_flight_requests().used(), 64);
        }
        assert_eq!(breakers.request().used(), 0);
        assert_eq!(breakers.field_data().used(), 0);
        assert_eq!(breakers.in_flight_requests().used(), 0);
        // The real aggregation now runs and still succeeds.
        let out = run(&set, &mapping, &matched, &breakers).expect("request fits");
        assert_eq!(out["m"]["value"], 64.0);
        assert_eq!(breakers.request().used(), 0, "released after success");
    }
}
