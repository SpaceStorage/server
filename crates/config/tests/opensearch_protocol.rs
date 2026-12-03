//! `protocols.opensearch` / `protocols.elasticsearch` and the `opensearch`
//! handler alias (`023` T011; FR-OS-009/FR-OS-010).

use spacestorage_config::error::ErrorCode;
use spacestorage_config::model::ProtocolsDecl;
use spacestorage_config::resolve::resolve;

fn parse_ok(text: &str) -> spacestorage_config::NodeConfig {
    let doc = spacestorage_config::parser::parse(text, "test.conf").expect("parse");
    resolve(&doc, "test.conf", &[]).expect("resolve")
}

#[test]
fn opensearch_and_elasticsearch_blocks_are_the_same_protocol_family() {
    let opensearch = parse_ok(
        r#"
node { name test; }
cluster { bootstrap; }
protocols { opensearch { } }
entrypoint search { address 127.0.0.1; port 9200; handler opensearch; plaintext; }
"#,
    );
    assert_eq!(opensearch.protocols.opensearch.handler, "elasticsearch");
    assert_eq!(
        opensearch.entrypoints[0].handler, "elasticsearch",
        "`handler opensearch` is an alias for the one elasticsearch handler"
    );
    assert_eq!(
        opensearch.entrypoints[0].handler,
        opensearch.protocols.opensearch.handler,
        "the entrypoint and the protocol family name the same handler"
    );

    let elasticsearch = parse_ok(
        r#"
node { name test; }
cluster { bootstrap; }
protocols { elasticsearch { } }
entrypoint search { address 127.0.0.1; port 9200; handler elasticsearch; plaintext; }
"#,
    );
    assert_eq!(
        elasticsearch.protocols.opensearch,
        opensearch.protocols.opensearch,
        "both spellings resolve to the same protocol declaration"
    );
    assert_eq!(elasticsearch.entrypoints[0].handler, "elasticsearch");
}

#[test]
fn serde_treats_elasticsearch_as_an_alias_of_opensearch() {
    let opensearch: ProtocolsDecl = serde_json::from_value(serde_json::json!({
        "opensearch": {}
    }))
    .expect("opensearch block");
    let elasticsearch: ProtocolsDecl = serde_json::from_value(serde_json::json!({
        "elasticsearch": {}
    }))
    .expect("elasticsearch alias");
    assert_eq!(opensearch.opensearch, elasticsearch.opensearch);
    assert_eq!(opensearch.opensearch.handler, "elasticsearch");
}

#[test]
fn unknown_protocol_block_is_refused_and_named() {
    let doc = spacestorage_config::parser::parse(
        r#"
node { name test; }
cluster { bootstrap; }
protocols { bogus { } }
entrypoint search { address 127.0.0.1; port 9200; handler elasticsearch; plaintext; }
"#,
        "test.conf",
    )
    .expect("parse");
    let errors = resolve(&doc, "test.conf", &[]).expect_err("unknown block refused");
    let error = errors
        .iter()
        .find(|error| error.code == ErrorCode::UnknownProtocolBlock.as_str())
        .unwrap_or_else(|| panic!("expected UnknownProtocolBlock, got {errors:?}"));
    assert!(
        error.message.contains("bogus"),
        "the refusal names the block: {error}"
    );
    assert_eq!(ErrorCode::UnknownProtocolBlock.as_str(), "unknown_protocol_block");
}
