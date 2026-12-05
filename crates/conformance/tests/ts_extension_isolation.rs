#![cfg(feature = "complete-product")]
//! Extension-path isolation for the 021 time-series additions: registering
//! `timeseries`, `timeseries_segment` and `mergetree` leaves every pre-existing
//! `TypeCatalog` descriptor and the baseline type count **byte-for-byte
//! unchanged** (FR-114 / SC-007 / DoD 2;
//! `contracts/type-registration.md` §4).
//!
//! Ordering matters and is the reason this file exists before T027/T028: the
//! baseline snapshot is taken **before** any registration, so the proof is not
//! vacuous.

use spacestorage_types::TypeCatalog;

/// The pre-extension complete-product catalog's descriptor count. Pinned so a
/// silent insertion into the baseline (rather than through the extension path)
/// fails loudly. Identical to the `020` `vector_extension_isolation` pin.
const BASELINE_TYPE_COUNT: usize = 32;

/// The three descriptors `register_timeseries_extension()` adds (and nothing
/// else).
const TIMESERIES_ADDITIONS: [&str; 3] = ["mergetree", "timeseries", "timeseries_segment"];

fn dump(cat: &TypeCatalog) -> Vec<(String, String)> {
    cat.names()
        .into_iter()
        .map(|name| {
            let desc = cat.get(&name).expect("registered descriptor");
            // `TypeDescriptor` has no `PartialEq`; the `Debug` form is a stable,
            // field-by-field snapshot of the whole descriptor.
            (name, format!("{desc:?}"))
        })
        .collect()
}

/// FR-114 / SC-007: the time-series extension path is purely additive.
#[test]
fn registering_timeseries_additions_leaves_the_baseline_byte_for_byte_unchanged() {
    // Snapshot BEFORE registration (T011 ordering requirement).
    let baseline = TypeCatalog::complete_product_base();
    let baseline_names = baseline.names();
    let baseline_count = baseline.len();
    let before = dump(&baseline);
    assert_eq!(baseline_count, BASELINE_TYPE_COUNT, "baseline type count");

    // Register the time-series additions through the `003` extension path.
    let mut extended = TypeCatalog::complete_product_base();
    extended.register_timeseries_extension();

    // Every pre-existing descriptor is byte-for-byte identical.
    for (name, snapshot) in &before {
        let after = extended
            .get(name)
            .unwrap_or_else(|| panic!("descriptor {name} disappeared after registration"));
        assert_eq!(
            &format!("{after:?}"),
            snapshot,
            "descriptor {name} was mutated by time-series registration (FR-114)"
        );
    }

    // Exactly the three documented descriptors were added, and no more.
    let mut added: Vec<String> = extended
        .names()
        .into_iter()
        .filter(|n| !baseline_names.contains(n))
        .collect();
    added.sort();
    assert_eq!(
        added,
        TIMESERIES_ADDITIONS
            .iter()
            .map(|s| (*s).to_string())
            .collect::<Vec<_>>()
    );
    assert_eq!(extended.len(), baseline_count + 3);

    // The baseline catalog itself was never mutated (value semantics).
    assert_eq!(baseline.len(), baseline_count);
    assert_eq!(baseline.names(), baseline_names);
    assert!(baseline.get("timeseries").is_none());
    assert!(baseline.get("timeseries_segment").is_none());
    assert!(baseline.get("mergetree").is_none());

    // `complete_product()` is base + vector (+2) + timeseries (+3) + search (+2)
    // + Cassandra (+2).
    let complete = TypeCatalog::complete_product();
    assert_eq!(complete.len(), baseline_count + 9);
    assert_eq!(
        complete.len(),
        TypeCatalog::complete_product_base().len() + 9
    );
    // The complete catalog has no duplicate-name shadowing: the dump is 1:1.
    assert_eq!(dump(&complete).len(), complete.len());
}

/// FR-114 / SC-007 / DoD 2: the baseline the additions are measured against is
/// the **vector** catalog — base + `register_vector_extension()` — so the
/// complete-product length grew by exactly the three time-series descriptors
/// over that baseline, and every vector descriptor is byte-for-byte unchanged.
#[test]
fn complete_product_grows_by_three_over_the_vector_baseline() {
    let mut vector_baseline = TypeCatalog::complete_product_base();
    vector_baseline.register_vector_extension();
    let vector_count = vector_baseline.len();
    let vector_names = vector_baseline.names();
    let before = dump(&vector_baseline);
    assert!(
        vector_count >= BASELINE_TYPE_COUNT + 2,
        "the vector extension adds at least its two descriptors: {vector_count}"
    );
    assert!(vector_baseline.get("vector").is_some());

    let mut with_timeseries = TypeCatalog::complete_product_base();
    with_timeseries.register_vector_extension();
    with_timeseries.register_timeseries_extension();

    // Exactly three new names, and the vector baseline is a strict subset.
    assert_eq!(with_timeseries.len(), vector_count + 3);
    let mut added: Vec<String> = with_timeseries
        .names()
        .into_iter()
        .filter(|name| !vector_names.contains(name))
        .collect();
    added.sort();
    assert_eq!(
        added,
        TIMESERIES_ADDITIONS
            .iter()
            .map(|s| (*s).to_string())
            .collect::<Vec<_>>()
    );

    // Every vector descriptor is byte-for-byte unchanged by the +3.
    for (name, snapshot) in &before {
        let after = with_timeseries
            .get(name)
            .unwrap_or_else(|| panic!("descriptor {name} disappeared after registration"));
        assert_eq!(
            &format!("{after:?}"),
            snapshot,
            "descriptor {name} was mutated by time-series registration (FR-114)"
        );
    }

    // The shipped `complete_product()` is exactly base + vector + timeseries
    // + search + Cassandra.
    let mut with_search = TypeCatalog::complete_product_base();
    with_search.register_vector_extension();
    with_search.register_timeseries_extension();
    with_search.register_search_extension();
    with_search.register_cassandra_extension();
    let complete = TypeCatalog::complete_product();
    assert_eq!(complete.len(), vector_baseline.len() + 7);
    assert_eq!(dump(&complete), dump(&with_search));
}

/// The new descriptors resolve through the catalog after registration only.
#[test]
fn the_three_new_descriptors_resolve_only_after_registration() {
    let base = TypeCatalog::complete_product_base();
    assert!(base.get("timeseries").is_none());
    assert!(base.get("timeseries_segment").is_none());
    assert!(base.get("mergetree").is_none());

    let complete = TypeCatalog::complete_product();
    assert_eq!(complete.get("timeseries").unwrap().name, "timeseries");
    assert_eq!(
        complete.get("timeseries_segment").unwrap().name,
        "timeseries_segment"
    );
    assert_eq!(complete.get("mergetree").unwrap().name, "mergetree");
    // Both declared container names resolve to the one L3 model.
    assert!(complete.resolve("timeseries").is_some());
    assert!(complete.resolve("timeseries_segment").is_some());
}
