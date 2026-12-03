//! `023` T227: HTTP framing fuzz gate (`FR-OS-102`, `FR-OS-110`).
//!
//! Drives the real [`RequestParser`] through the committed corpus
//! (`tests/fixtures/fuzz/http_corpus.json`) and seeded mutations of it:
//!
//! * every corpus entry must reach exactly the classification it documents —
//!   complete (with its method and path), need-more, or a refusal with the
//!   documented status and `error.type`;
//! * every refusal must be the documented envelope (`error.type`, one
//!   `root_cause`, matching `status`, no legacy `"Error"` phrase, no
//!   credential) and `error_trace` alone may add a stack trace;
//! * a declared `Content-Length` or chunk chain over the limit is `413` and the
//!   parser does not allocate for the declared size; a header section over the
//!   default limit is `431`;
//! * seeded mutations never panic and never consume more bytes than they were
//!   given, so the parser cannot read out of bounds or loop.
//!
//! Run: `cargo test -p spacestorage-handler-elasticsearch --test http_fuzz`

use std::collections::BTreeSet;

use spacestorage_handler_elasticsearch::http::fuzz::{
    self, fuzz_case, load_corpus, mutate, parse_once, Expect, Outcome, Rng,
};
use spacestorage_handler_elasticsearch::http::request::{HttpLimits, ParseState, RequestParser};

/// The committed corpus, compiled in so the gate cannot silently read nothing.
const CORPUS: &str = include_str!("fixtures/fuzz/http_corpus.json");

fn corpus() -> Vec<fuzz::Case> {
    load_corpus(CORPUS).expect("the committed fuzz corpus loads")
}

#[test]
fn corpus_parses_to_its_documented_outcome() {
    let cases = corpus();
    assert!(
        cases.len() >= 25,
        "the corpus shrank to {} cases",
        cases.len()
    );

    for case in &cases {
        case.check()
            .unwrap_or_else(|error| panic!("corpus case `{}` failed: {error}", case.name));
    }

    // The corpus must actually cover each axis, not only happy paths.
    let complete = cases.iter().filter(|c| c.expect == Expect::Complete).count();
    let need_more = cases.iter().filter(|c| c.expect == Expect::NeedMore).count();
    let refused: BTreeSet<u16> = cases
        .iter()
        .filter_map(|case| match case.expect {
            Expect::Refused { status, .. } => Some(status),
            _ => None,
        })
        .collect();
    assert!(complete >= 5, "only {complete} complete cases");
    assert!(need_more >= 2, "only {need_more} need-more cases");
    assert!(refused.contains(&400), "no 400 case");
    assert!(refused.contains(&413), "no 413 case");
    assert!(refused.contains(&431), "no 431 case");
    assert!(
        cases.iter().any(|c| c.content_encoding.as_deref() == Some("gzip")),
        "no gzip body case"
    );
    assert!(
        cases.iter().any(|c| c.name.contains("chunked")),
        "no chunked framing case"
    );
}

#[test]
fn every_refusal_is_the_documented_envelope() {
    let cases = corpus();
    let mut checked = 0usize;
    for case in &cases {
        let Expect::Refused {
            status,
            error_type,
        } = &case.expect
        else {
            continue;
        };
        let Outcome::Refused(error) = parse_once(&case.request, case.limits) else {
            panic!("{} did not refuse", case.name);
        };
        assert_eq!(error.status, *status, "{} status", case.name);
        if let Some(expected) = error_type {
            assert_eq!(error.resolved_type, expected, "{} error.type", case.name);
        }

        let plain = error.envelope(false);
        assert_eq!(plain["error"]["type"], error.resolved_type);
        assert_eq!(
            plain["error"]["root_cause"]
                .as_array()
                .expect("root_cause is an array")
                .len(),
            1
        );
        assert!(plain["error"].get("stack_trace").is_none());

        let traced = error.envelope(true);
        assert!(
            traced["error"]["root_cause"][0]["stack_trace"].is_string(),
            "{} error_trace did not add a stack trace",
            case.name
        );
        assert_ne!(error.reason_phrase(), "Error", "{} reason phrase", case.name);
        assert!(
            !error.reason.to_ascii_lowercase().contains("password"),
            "{} leaks a credential",
            case.name
        );
        checked += 1;
    }
    assert!(checked >= 10, "only {checked} refusals were inspected");
}

#[test]
fn a_declared_body_over_the_limit_is_refused_without_allocating() {
    let raw = b"PUT /i/_doc/1 HTTP/1.1\r\nHost: x\r\nContent-Length: 900000000\r\n\r\n";
    let mut parser = RequestParser::new(HttpLimits::default());
    parser.feed(raw).expect("the head fits");
    match parser.poll() {
        ParseState::BadRequest(error) => {
            assert_eq!(error.status, 413);
            assert_eq!(error.resolved_type, "content_too_long");
        }
        other => panic!("expected 413, got {other:?}"),
    }
    assert!(
        parser.buffered().len() <= raw.len(),
        "the parser allocated {} bytes for a {} byte request",
        parser.buffered().len(),
        raw.len()
    );
}

#[test]
fn a_chunk_chain_over_the_limit_is_refused_without_overflowing() {
    // `usize::MAX` as a chunk size must be a 413, never an arithmetic panic.
    let raw = b"POST / HTTP/1.1\r\nHost: x\r\nTransfer-Encoding: chunked\r\n\r\nFFFFFFFFFFFFFFFF\r\n";
    match parse_once(raw, HttpLimits::default()) {
        Outcome::Refused(error) => {
            assert_eq!(error.status, 413);
            assert_eq!(error.resolved_type, "content_too_long");
        }
        other => panic!("expected 413, got {other:?}"),
    }
}

#[test]
fn a_header_section_over_the_default_limit_is_431() {
    let mut raw = b"GET / HTTP/1.1\r\n".to_vec();
    while raw.len() <= HttpLimits::default().max_header_bytes {
        raw.extend_from_slice(b"X-Pad: aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa\r\n");
    }
    match parse_once(&raw, HttpLimits::default()) {
        Outcome::Refused(error) => {
            assert_eq!(error.status, 431);
            assert_eq!(error.resolved_type, "request_header_fields_too_large");
        }
        other => panic!("expected 431, got {other:?}"),
    }
}

#[test]
fn seeded_mutation_never_panics_or_escapes_the_limits() {
    let cases = corpus();
    let mut accepted = 0usize;
    for case in &cases {
        for seed in 1..=8 {
            accepted += fuzz_case(case, seed, 256)
                .unwrap_or_else(|error| panic!("{} seed {seed}: {error}", case.name));
        }
    }
    assert!(
        accepted > 0,
        "no mutated input ever parsed; the mutator is not exercising the parser"
    );
    eprintln!("{accepted} mutated inputs parsed across {} cases", cases.len());
}

#[test]
fn mutation_is_reproducible_from_its_seed() {
    let base = b"POST / HTTP/1.1\r\nHost: x\r\nContent-Length: 2\r\n\r\n{}";
    let mut left = Rng::new(99);
    let mut right = Rng::new(99);
    for _ in 0..32 {
        assert_eq!(mutate(&mut left, base), mutate(&mut right, base));
    }
    // And a different seed produces a different stream.
    let mut other = Rng::new(100);
    let differ = (0..32).any(|_| mutate(&mut other, base) != {
        let mut same = Rng::new(99);
        mutate(&mut same, base)
    });
    assert!(differ, "two seeds produced the same mutation stream");
}
