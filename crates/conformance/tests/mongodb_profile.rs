//! MongoDB profile fence (`026` T008, T009).
//!
//! `mongodb` is a complete-product-only handler: the first binary forbids it at
//! validation time and `handlers-complete` does not list it, while the linked
//! node still reports it in `built_handler_names()`.

use spacestorage_compat::DialectProfile;
use spacestorage_config::{ValidateOptions, parse_validate};
use spacestorage_conformance::first_binary_handler_names;
use std::path::Path;

/// MDB-FB-001: a first-binary config naming `handler mongodb` fails with
/// `entrypoint_unknown_handler`.
#[test]
fn first_binary_unknown_handler() {
    let conf = r#"
node { name n; }
cluster { bootstrap; }
entrypoint mongodb { address 127.0.0.1; port 27017; handler mongodb; plaintext; }
"#;
    let err = parse_validate(
        conf,
        &Path::new("test.conf"),
        &[],
        first_binary_handler_names(),
        ValidateOptions::first_binary(),
    )
    .unwrap_err();
    let hit = err
        .iter()
        .find(|e| e.code == "entrypoint_unknown_handler")
        .unwrap_or_else(|| panic!("expected entrypoint_unknown_handler, got {err:?}"));
    assert!(
        hit.message.contains("mongodb"),
        "the refusal must name the handler: {hit:?}"
    );
}

/// MDB-FB-002: `mongodb` is built (node inventory) and allowed only in the
/// complete product; `handlers-complete` keeps its eight protocol names.
#[test]
fn complete_product_registers() {
    assert!(
        spacestorage_node::built_handler_names().contains(&"mongodb"),
        "node links the mongodb handler unconditionally"
    );
    assert!(
        !DialectProfile::HandlersComplete
            .protocol_handlers()
            .contains(&"mongodb"),
        "handlers-complete must not gain the complete-product-only handler"
    );
    assert!(
        DialectProfile::CompleteProduct
            .protocol_handlers()
            .contains(&"mongodb"),
        "the complete product serves mongodb"
    );
    assert!(DialectProfile::CompleteProduct.allows_handler("mongodb"));
    assert!(!DialectProfile::FirstBinary.allows_handler("mongodb"));
}
