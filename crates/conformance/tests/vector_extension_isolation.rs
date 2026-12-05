#![cfg(feature = "complete-product")]
//! Extension-path isolation: registering the 020 vector additions leaves every
//! pre-existing `TypeCatalog` descriptor and the baseline type count
//! **byte-for-byte unchanged** (FR-154 / SC-008; T008/T150).
//!
//! The baseline snapshot is taken **before** any registration, exactly as the
//! contract requires, so the proof is not vacuous.

use spacestorage_types::TypeCatalog;

/// The pre-vector complete-product catalog's descriptor count. Pinned so a
/// silent insertion into the baseline (rather than through the extension path)
/// fails loudly.
const BASELINE_TYPE_COUNT: usize = 32;

fn dump(cat: &TypeCatalog) -> Vec<(String, String)> {
    cat.names()
        .into_iter()
        .map(|name| {
            let desc = cat.get(&name).expect("registered descriptor");
            // `TypeDescriptor` has no `PartialEq`; the `Debug` form is a stable,
            // byte-for-byte snapshot of every field.
            (name, format!("{desc:?}"))
        })
        .collect()
}

/// FR-154 / SC-008: the extension path is purely additive.
#[test]
fn registering_vector_additions_leaves_the_baseline_byte_for_byte_unchanged() {
    // Snapshot BEFORE registration (T008 ordering requirement).
    let baseline = TypeCatalog::complete_product_base();
    let baseline_names = baseline.names();
    let baseline_count = baseline.len();
    let before = dump(&baseline);
    assert_eq!(baseline_count, BASELINE_TYPE_COUNT, "baseline type count");

    // Register the vector additions through the `003` extension path.
    let mut extended = TypeCatalog::complete_product_base();
    extended.register_vector_extension();

    // Every pre-existing descriptor is byte-for-byte identical.
    for (name, snapshot) in &before {
        let after = extended
            .get(name)
            .unwrap_or_else(|| panic!("descriptor {name} disappeared after registration"));
        assert_eq!(
            &format!("{after:?}"),
            snapshot,
            "descriptor {name} was mutated by vector registration (FR-154)"
        );
    }

    // Exactly the two documented new descriptors were added, and no more.
    let mut added: Vec<String> = extended
        .names()
        .into_iter()
        .filter(|n| !baseline_names.contains(n))
        .collect();
    added.sort();
    assert_eq!(
        added,
        vec!["vector_collection".to_string(), "vector_search".to_string()]
    );
    assert_eq!(extended.len(), baseline_count + 2);

    // The baseline catalog itself was never mutated (value semantics).
    assert_eq!(baseline.len(), baseline_count);
    assert_eq!(baseline.names(), baseline_names);
    assert!(baseline.get("vector_collection").is_none());
    assert!(baseline.get("vector_search").is_none());

    // `complete_product()` is now base + vector (+2) + time-series (+3)
    // + search (+2) + cassandra (+2). The `+ 2` above still describes the vector
    // extension alone, so the `020` isolation proof is untouched
    // (`021` T031, `023` T010, `024` cassandra inventory).
    let complete = TypeCatalog::complete_product();
    assert_eq!(complete.len(), baseline_count + 9);
    assert_eq!(dump(&complete).len(), complete.len());
}

/// The two new descriptors resolve through both machine and display names.
#[test]
fn the_two_new_descriptors_resolve() {
    let cat = TypeCatalog::complete_product();
    assert_eq!(
        cat.get("vector_collection").unwrap().name,
        "vector_collection"
    );
    assert_eq!(cat.get("vector_search").unwrap().name, "vector_search");
    assert!(cat.resolve("Vector Collection").is_some());
    // `vector_search` is a StorageModel (not an `L3Model`), so it resolves by
    // machine name rather than a display-name parse.
    assert!(cat.resolve("vector_search").is_some());
}
