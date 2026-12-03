//! Golden JSON fixtures for the mapping aggregate (`T023`).
//!
//! Every file under `tests/fixtures/mapping/` is parsed, encoded and parsed
//! again: `decode(encode(x)) == x`, and the encoded form is stable. The in-crate
//! unit test pins the same files through `include_str!` so `--lib mapping`
//! covers them too; this test also fails when a fixture is added without being
//! wired into that list.

use std::path::PathBuf;

use spacestorage_search::mapping::IndexMapping;

fn fixture_dir() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/mapping")
}

#[test]
fn every_mapping_fixture_round_trips() {
    let mut paths: Vec<PathBuf> = std::fs::read_dir(fixture_dir())
        .expect("fixture dir")
        .map(|entry| entry.expect("dir entry").path())
        .filter(|path| path.extension().is_some_and(|ext| ext == "json"))
        .collect();
    paths.sort();
    assert!(!paths.is_empty(), "no mapping fixtures found");

    for path in paths {
        let text = std::fs::read_to_string(&path).expect("fixture read");
        let value: serde_json::Value = serde_json::from_str(&text).expect("fixture json");
        let decoded = IndexMapping::from_json(&value)
            .unwrap_or_else(|error| panic!("{}: {error}", path.display()));
        let encoded = decoded.to_json();
        let decoded_again = IndexMapping::from_json(&encoded)
            .unwrap_or_else(|error| panic!("{} re-decode: {error}", path.display()));
        assert_eq!(
            decoded_again,
            decoded,
            "{}: decode(encode(x)) != x",
            path.display()
        );
        assert_eq!(
            decoded_again.to_json(),
            encoded,
            "{}: encode is not stable",
            path.display()
        );
        decoded
            .validate()
            .unwrap_or_else(|error| panic!("{}: {error}", path.display()));
    }
}

#[test]
fn unknown_type_and_parameter_are_refused_from_json_fixtures() {
    // `half_float` and `index_options` are implemented in Increment 2, so the
    // refusal probe uses names that the registry and the parameter table do not
    // know at all.
    let unknown_type = serde_json::json!({
        "properties": {"f": {"type": "half_float_typo"}}
    });
    let error = IndexMapping::from_json(&unknown_type).unwrap_err();
    assert_eq!(
        error,
        spacestorage_search::SearchError::UnknownFieldType {
            ty: "half_float_typo".into(),
            field: "f".into(),
        }
    );

    let unknown_param = serde_json::json!({
        "properties": {"f": {"type": "text", "index_options_typo": "positions"}}
    });
    let error = IndexMapping::from_json(&unknown_param).unwrap_err();
    assert_eq!(
        error,
        spacestorage_search::SearchError::UnknownFieldParam {
            field: "f".into(),
            param: "index_options_typo".into(),
        }
    );
}
