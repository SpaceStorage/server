#![cfg(feature = "complete-product")]
//! Extension-path isolation for the 023 search additions (`T010`).
//!
//! Registering `search_index` and `document_index` leaves every pre-existing
//! `TypeCatalog` descriptor and the baseline type count **byte-for-byte
//! unchanged** (`FR-OS-002`, `FR-OS-006`). The two descriptors carry exactly
//! `research.md` R13's op sets, and a first-binary node refuses both names as
//! `type_too_new` through `refuse_type_too_new`.

use spacestorage_compat::{refuse_type_too_new, CompatError, ProductVersion};
use spacestorage_types::TypeCatalog;

/// The pre-extension complete-product catalog's descriptor count, identical to
/// the `020`/`021` pins.
const BASELINE_TYPE_COUNT: usize = 32;

/// Exactly the names `register_search_extension()` adds.
const SEARCH_ADDITIONS: [&str; 2] = ["document_index", "search_index"];

/// R13's authoritative op sets.
const SEARCH_INDEX_OPS: [&str; 5] =
    ["search", "mget", "bulk", "update_by_query", "delete_by_query"];
const DOCUMENT_INDEX_OPS: [&str; 3] = ["read", "write", "delete"];

fn dump(cat: &TypeCatalog) -> Vec<(String, String)> {
    cat.names()
        .into_iter()
        .map(|name| {
            let desc = cat.get(&name).expect("registered descriptor");
            (name, format!("{desc:?}"))
        })
        .collect()
}

/// `FR-OS-002`/`FR-OS-006`: the search extension path is purely additive.
#[test]
fn registering_search_additions_leaves_the_baseline_byte_for_byte_unchanged() {
    // Snapshot BEFORE registration, so the proof is not vacuous.
    let baseline = TypeCatalog::complete_product_base();
    let baseline_names = baseline.names();
    let baseline_count = baseline.len();
    let before = dump(&baseline);
    assert_eq!(baseline_count, BASELINE_TYPE_COUNT, "baseline type count");

    let mut extended = TypeCatalog::complete_product_base();
    extended.register_search_extension();

    // Every pre-existing descriptor is byte-for-byte identical.
    for (name, snapshot) in &before {
        let after = extended
            .get(name)
            .unwrap_or_else(|| panic!("descriptor {name} disappeared after registration"));
        assert_eq!(
            &format!("{after:?}"),
            snapshot,
            "descriptor {name} was mutated by search registration (FR-OS-002)"
        );
    }

    // Exactly the two documented descriptors were added, and no more.
    let mut added: Vec<String> = extended
        .names()
        .into_iter()
        .filter(|name| !baseline_names.contains(name))
        .collect();
    added.sort();
    assert_eq!(
        added,
        SEARCH_ADDITIONS
            .iter()
            .map(|name| (*name).to_string())
            .collect::<Vec<_>>()
    );
    assert_eq!(extended.len(), baseline_count + 2);

    // The baseline catalog itself was never mutated (value semantics).
    assert_eq!(baseline.len(), baseline_count);
    assert_eq!(baseline.names(), baseline_names);
    assert!(baseline.get("search_index").is_none());
    assert!(baseline.get("document_index").is_none());

    // `complete_product()` is base + 2 vector + 3 time-series + 2 search
    // + 2 Cassandra (`025`: `cassandra_keyspace`/`cassandra_table` L3;
    // `mergetree` already sits in the L0 baseline).
    let complete = TypeCatalog::complete_product();
    assert_eq!(complete.len(), baseline_count + 9);
    assert_eq!(
        complete.len(),
        TypeCatalog::complete_product_base().len() + 9
    );
    assert_eq!(dump(&complete).len(), complete.len());
}

/// `R13`: the two descriptors carry exactly the documented op sets and flags.
#[test]
fn search_descriptors_carry_r13_operation_sets() {
    let complete = TypeCatalog::complete_product();

    let search = complete.get("search_index").expect("search_index");
    assert_eq!(search.operations, SEARCH_INDEX_OPS.to_vec());
    assert_eq!(
        search.level,
        spacestorage_types::descriptor::Level::L3,
        "search_index is L3"
    );
    assert_eq!(search.kind, spacestorage_types::descriptor::Kind::StorageModel);
    assert!(search.schema_required);
    assert!(search.snapshot_capable);

    let document = complete.get("document_index").expect("document_index");
    assert_eq!(document.operations, DOCUMENT_INDEX_OPS.to_vec());
    assert_eq!(document.level, spacestorage_types::descriptor::Level::L2);
    assert_eq!(document.kind, spacestorage_types::descriptor::Kind::Abstraction);
    assert!(!document.schema_required);
    assert!(document.snapshot_capable);

    // No broader op list leaks in from the route layer.
    assert_eq!(search.operations.len(), 5);
    assert_eq!(document.operations.len(), 3);
}

/// A first-binary node refuses both names as `type_too_new`, before creating.
#[test]
fn first_binary_refuses_both_search_names() {
    let first = TypeCatalog::first_binary();
    assert!(first.get("search_index").is_none());
    assert!(first.get("document_index").is_none());

    let complete = TypeCatalog::complete_product();
    for name in SEARCH_ADDITIONS {
        let descriptor = complete.get(name).expect("descriptor");
        assert_eq!(
            descriptor.introduced_in,
            ProductVersion::COMPLETE_PRODUCT,
            "{name} is complete-product only"
        );
        let error = refuse_type_too_new(
            ProductVersion::FIRST_BINARY,
            name,
            descriptor.introduced_in,
        )
        .unwrap_err();
        assert!(
            matches!(
                &error,
                CompatError::TypeTooNew { type_name, introduced_in, local }
                    if type_name == name && *introduced_in == 2 && *local == 1
            ),
            "{name}: {error:?}"
        );
        assert!(error.to_string().contains("type_too_new"), "{error}");
        assert!(error.to_string().contains(name), "{error}");

        // At the complete-product version the same check passes.
        refuse_type_too_new(
            ProductVersion::COMPLETE_PRODUCT,
            name,
            descriptor.introduced_in,
        )
        .expect("complete-product accepts its own names");
    }
}
