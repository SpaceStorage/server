//! `023` T228: segment fuzz gate (`T038`, `contracts/segment-format-v1.md`).
//!
//! Builds the deterministic [`fuzz::fixture`] segment in-process, then proves:
//!
//! * **every truncation** — all prefix lengths and every section/chunk/footer
//!   boundary — is refused with a documented `SegmentError` code; not one opens;
//! * **structural mutations** — version, counts, type/flags/name, section
//!   ids/offsets/counts, chunk-index range and trailer, re-signed so the
//!   structural rule fires instead of the checksum — never panic, and an image
//!   that still opens is fully exercised;
//! * **seeded body mutations** never panic, and every open is decoded through
//!   `terms`/`postings`/`norms`/`dv_*`/`vectors`/`stored`/`live`/`field_stats`.
//!
//! Run: `cargo test -p spacestorage-search --test segment_fuzz`

use spacestorage_search::seg::fuzz::{
    self, body_offsets, mutation_sweep, structural_offsets, structural_sweep, truncation_sweep,
    REFUSAL_CODES,
};

#[test]
fn every_truncation_is_refused() {
    let fixture = fuzz::fixture();
    assert!(
        fixture.image.len() > 512,
        "the fixture is too small to fuzz ({} bytes)",
        fixture.image.len()
    );

    // The untruncated fixture must open, or the sweep proves nothing.
    let report = truncation_sweep(&fixture);
    assert_eq!(
        report.opened, 0,
        "{} truncated image(s) opened: {}",
        report.opened,
        report
            .codes
            .iter()
            .map(|(code, count)| format!("{code}×{count}"))
            .collect::<Vec<_>>()
            .join(", ")
    );
    assert_eq!(report.attempts, report.refused + report.panics.len());
    assert!(
        report.is_clean(),
        "a truncation panicked or produced an undocumented code: {}",
        report.summary()
    );
    assert!(
        report.codes.len() >= 2,
        "one code covered every truncation, the sweep is too shallow: {}",
        report.summary()
    );
}

#[test]
fn the_fixture_round_trips_every_section() {
    let fixture = fuzz::fixture();
    let reader = spacestorage_search::seg::SegmentReader::from_bytes(fixture.image.clone())
        .expect("the fixture opens");
    assert_eq!(reader.max_doc(), 3);
    assert_eq!(reader.field_id("title"), Some(1));
    assert_eq!(reader.field_id("embedding"), Some(4));
    assert!(reader.terms(1).unwrap().is_some());
    assert!(reader.postings(1).unwrap().len() >= 2);
    assert!(reader.norms(1).unwrap().is_some());
    assert!(reader.dv_ord(2).unwrap().is_some());
    assert!(reader.dv_num(3).unwrap().is_some());
    assert!(reader.dv_sorted(3).unwrap().is_some());
    assert!(reader.vectors(4).unwrap().is_some());
    assert!(reader.stored_doc(0).unwrap().is_some());
    assert!(reader.is_live(2));
    assert!(!reader.field_stats().unwrap().is_empty());
    assert!(reader.section_ids().contains(&1));
}

/// The footer walk in [`structural_offsets`] must land exactly on the trailer.
#[test]
fn structural_offsets_cover_the_whole_footer() {
    let fixture = fuzz::fixture();
    let offsets = structural_offsets(&fixture);
    let (last_label, last) = *offsets.last().expect("offsets are produced");
    assert_eq!(last_label, "footer.footer_len");
    assert_eq!(
        last + 4,
        fixture.image.len(),
        "the walk missed {} trailing byte(s)",
        fixture.image.len() - (last + 4)
    );
    // Byte-mutation sites must be in bounds.
    for (label, offset) in offsets.iter().chain(body_offsets(&fixture).iter()) {
        assert!(
            *offset < fixture.image.len(),
            "{label} points past the image at {offset}"
        );
    }
}

#[test]
fn structural_mutations_never_panic() {
    let fixture = fuzz::fixture();
    let report = structural_sweep(&fixture);
    assert!(
        report.is_clean(),
        "a structural mutation panicked or was refused with an undocumented code: {}",
        report.summary()
    );
    assert_eq!(report.attempts, report.refused + report.opened);
    assert_eq!(report.attempts, report.refused + report.exercised);
    assert!(
        report.refused > 0,
        "no structural mutation was refused: {}",
        report.summary()
    );
    assert!(
        report.codes.len() >= 3,
        "too few distinct structural refusals: {}",
        report.summary()
    );
    assert!(
        report.opened > 0,
        "no mutated image survived its structural mutation, so the decode path \
         of an opened image was never exercised: {}",
        report.summary()
    );
    eprintln!("{}", report.summary());
}

#[test]
fn seeded_body_mutations_never_panic() {
    let fixture = fuzz::fixture();
    let mut total = 0usize;
    for seed in 1..=8 {
        let report = mutation_sweep(&fixture, seed, 128);
        assert!(
            report.is_clean(),
            "seed {seed} panicked or produced an undocumented code: {}",
            report.summary()
        );
        assert_eq!(report.attempts, 128);
        assert_eq!(report.attempts, report.refused + report.exercised);
        assert!(
            report.refused > 0,
            "seed {seed} never refused a corrupted image: {}",
            report.summary()
        );
        total += report.exercised;
    }
    eprintln!("{total} mutated images still opened and were fully exercised");
}

#[test]
fn a_body_byte_change_without_resigning_is_a_checksum_failure() {
    // The CRC covers the footer; a body mutation is caught by the section
    // headers/checksums themselves, but a footer mutation without a re-sign
    // must be the checksum that fires.
    let fixture = fuzz::fixture();
    let mut image = fixture.image.clone();
    image[fixture.footer_start() + 8] ^= 0xff; // inside the footer, not the magic
    match fuzz::inspect(image) {
        fuzz::Verdict::Refused(code) => assert_eq!(code, "footer_checksum_failed"),
        other => panic!("expected footer_checksum_failed, got {other:?}"),
    }
}

/// Every documented refusal code is one the harness knows about.
#[test]
fn the_refusal_code_list_is_the_documented_one() {
    assert!(REFUSAL_CODES.contains(&"truncated_segment"));
    assert!(REFUSAL_CODES.contains(&"unsupported_segment_version"));
    assert!(REFUSAL_CODES.contains(&"footer_checksum_failed"));
    assert_eq!(
        REFUSAL_CODES
            .iter()
            .copied()
            .collect::<std::collections::BTreeSet<_>>()
            .len(),
        REFUSAL_CODES.len(),
        "the refusal code list contains a duplicate"
    );
}
