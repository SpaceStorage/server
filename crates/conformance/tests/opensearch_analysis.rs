//! `023` T076–T079: `_analyze` over the live HTTP surface.
//!
//! Every case boots a fresh [`OsLab`], writes a real synonym file, and drives
//! the real router. Tokens, positions, offsets and the `detail` trace are read
//! from the response, not inferred.

#![cfg(feature = "opensearch")]

mod support;

use serde_json::{json, Value};

use support::os_live::{OsLab, Reply};

async fn analyze(lab: &OsLab, path: &str, body: Value) -> Reply {
    lab.json("POST", path, &body).await
}

fn terms(reply: &Reply) -> Vec<String> {
    reply.json()["tokens"]
        .as_array()
        .unwrap_or_else(|| panic!("tokens missing: {}", reply.text()))
        .iter()
        .map(|token| token["token"].as_str().expect("token").to_string())
        .collect()
}

fn positions(reply: &Reply) -> Vec<u64> {
    reply.json()["tokens"]
        .as_array()
        .expect("tokens")
        .iter()
        .map(|token| token["position"].as_u64().expect("position"))
        .collect()
}

fn trace_names(value: &Value, key: &str) -> Vec<String> {
    value[key]
        .as_array()
        .unwrap_or_else(|| panic!("{key} missing: {value}"))
        .iter()
        .map(|item| item["name"].as_str().expect("name").to_string())
        .collect()
}

async fn create_analysis_index(lab: &OsLab) {
    std::fs::write(lab.data.join("synonyms.txt"), "fast => quick, speedy\n")
        .expect("write synonym file");
    let reply = lab
        .json(
            "PUT",
            "/analysis",
            &json!({
                "settings": {
                    "number_of_replicas": 0,
                    "analysis": {
                        "char_filter": {
                            "strip_html": {"type": "html_strip"}
                        },
                        "tokenizer": {
                            "my_tok": {"type": "standard"}
                        },
                        "filter": {
                            "my_syn": {
                                "type": "synonym_graph",
                                "synonyms_path": "synonyms.txt",
                                "ignore_case": true
                            }
                        },
                        "analyzer": {
                            "my_analyzer": {
                                "type": "custom",
                                "char_filter": ["strip_html"],
                                "tokenizer": "my_tok",
                                "filter": ["lowercase", "my_syn"]
                            }
                        },
                        "normalizer": {
                            "my_normalizer": {
                                "type": "custom",
                                "filter": ["asciifolding", "lowercase"]
                            }
                        }
                    }
                },
                "mappings": {
                    "properties": {
                        "body": {"type": "text", "analyzer": "my_analyzer"}
                    }
                }
            }),
        )
        .await;
    assert_eq!(reply.status, 200, "{}", reply.text());
}

// ---------------------------------------------------------------------------
// T079 — tokens with positions and offsets
// ---------------------------------------------------------------------------

#[tokio::test]
async fn os_analyze_tokens_positions_offsets() {
    let lab = OsLab::boot().await;
    let reply = analyze(&lab, "/_analyze", json!({"text": "The Quick brown fox"})).await;
    assert_eq!(reply.status, 200, "{}", reply.text());
    assert_eq!(terms(&reply), ["the", "quick", "brown", "fox"]);
    assert_eq!(positions(&reply), [0, 1, 2, 3]);

    let tokens = reply.json()["tokens"].clone();
    let spans: Vec<(u64, u64)> = tokens
        .as_array()
        .expect("tokens")
        .iter()
        .map(|token| {
            (
                token["start_offset"].as_u64().expect("start_offset"),
                token["end_offset"].as_u64().expect("end_offset"),
            )
        })
        .collect();
    assert_eq!(spans, [(0, 3), (4, 9), (10, 15), (16, 19)]);
    assert_eq!(tokens[0]["type"], "<ALPHANUM>");

    // GET is served for the same route.
    let get = lab
        .json("GET", "/_analyze", &json!({"text": "two words"}))
        .await;
    assert_eq!(get.status, 200, "{}", get.text());
    assert_eq!(terms(&get), ["two", "words"]);
}

#[tokio::test]
async fn os_analyze_single_text_and_keyword_normalizer() {
    let lab = OsLab::boot().await;
    // Leading/trailing whitespace does not produce empty tokens.
    let keyword = analyze(&lab, "/_analyze", json!({"text": " Already indexed "})).await;
    assert_eq!(keyword.status, 200, "{}", keyword.text());
    assert_eq!(terms(&keyword), ["already", "indexed"]);

    // A stop filter leaves a position gap rather than renumbering the tokens.
    let stopped = analyze(&lab, "/_analyze", json!({"analyzer": "stop", "text": "the quick fox"})).await;
    assert_eq!(stopped.status, 200, "{}", stopped.text());
    assert_eq!(terms(&stopped), ["quick", "fox"]);
    assert_eq!(positions(&stopped), [1, 2]);
}

// ---------------------------------------------------------------------------
// T076–T078 — custom components from index settings, field and inline chains
// ---------------------------------------------------------------------------

#[tokio::test]
async fn os_analyze_custom_analyzer() {
    let lab = OsLab::boot().await;
    create_analysis_index(&lab).await;

    let reply = analyze(
        &lab,
        "/analysis/_analyze",
        json!({"analyzer": "my_analyzer", "text": "One <em>fast</em> fox", "explain": true, "attributes": ["positionLength"]}),
    )
    .await;
    assert_eq!(reply.status, 200, "{}", reply.text());
    assert_eq!(terms(&reply), ["one", "quick", "speedy", "fox"]);
    // `fast` expands to two alternatives at the same position; the token after
    // the phrase keeps its original position.
    assert_eq!(positions(&reply), [0, 1, 1, 2]);

    let body = reply.json();
    let tokens = body["tokens"].as_array().expect("tokens");
    assert_eq!(tokens[1]["start_offset"], 8);
    assert_eq!(tokens[1]["end_offset"], 12);
    assert_eq!(tokens[1]["positionLength"], 1);

    let detail = &body["detail"];
    assert_eq!(detail["custom_analyzer"], true);
    assert_eq!(trace_names(detail, "charfilters"), ["html_strip"]);
    assert_eq!(
        detail["charfilters"][0]["filtered_text"],
        "One fast fox",
        "html_strip must remap offsets, not change the text it reports"
    );
    assert_eq!(detail["tokenizer"]["name"], "standard");
    assert_eq!(trace_names(detail, "tokenfilters"), ["lowercase", "synonym_graph"]);

    // The field's declared analyzer is used when only `field` is supplied.
    let by_field = analyze(
        &lab,
        "/analysis/_analyze",
        json!({"field": "body", "text": "One fast fox"}),
    )
    .await;
    assert_eq!(by_field.status, 200, "{}", by_field.text());
    assert_eq!(terms(&by_field), ["one", "quick", "speedy", "fox"]);
    assert_eq!(positions(&by_field), [0, 1, 1, 2]);

    // A custom normalizer is a keyword-level chain.
    let normalized = analyze(
        &lab,
        "/analysis/_analyze",
        json!({"normalizer": "my_normalizer", "text": "Crème BRÛLÉE"}),
    )
    .await;
    assert_eq!(normalized.status, 200, "{}", normalized.text());
    assert_eq!(terms(&normalized), ["creme brulee"]);
}

#[tokio::test]
async fn os_analyze_inline_chain() {
    let lab = OsLab::boot().await;

    let stemmed = analyze(
        &lab,
        "/_analyze",
        json!({
            "tokenizer": "whitespace",
            "filter": [{"stemmer": {"language": "english"}}],
            "text": "running jumped"
        }),
    )
    .await;
    assert_eq!(stemmed.status, 200, "{}", stemmed.text());
    assert_eq!(terms(&stemmed), ["run", "jump"]);

    let ngrams = analyze(
        &lab,
        "/_analyze",
        json!({
            "tokenizer": "keyword",
            "filter": [{"edge_ngram": {"min_gram": 2, "max_gram": 3}}],
            "text": "abcd"
        }),
    )
    .await;
    assert_eq!(ngrams.status, 200, "{}", ngrams.text());
    assert_eq!(terms(&ngrams), ["ab", "abc"]);
    assert_eq!(positions(&ngrams), [0, 0]);

    let char_filtered = analyze(
        &lab,
        "/_analyze",
        json!({
            "tokenizer": "whitespace",
            "char_filter": [{"mapping": {"mappings": ["ph=>f"]}}],
            "text": "phone"
        }),
    )
    .await;
    assert_eq!(char_filtered.status, 200, "{}", char_filtered.text());
    assert_eq!(terms(&char_filtered), ["fone"]);
}

// ---------------------------------------------------------------------------
// T079 — multiple texts, attributes and bytes
// ---------------------------------------------------------------------------

#[tokio::test]
async fn os_analyze_multiple_texts_and_attributes() {
    let lab = OsLab::boot().await;
    let reply = analyze(
        &lab,
        "/_analyze",
        json!({
            "text": ["a b", "c d"],
            "attributes": ["positionLength", "keyword", "bytes"]
        }),
    )
    .await;
    assert_eq!(reply.status, 200, "{}", reply.text());
    assert_eq!(terms(&reply), ["a", "b", "c", "d"]);
    assert_eq!(positions(&reply), [0, 1, 2, 3]);

    let tokens = reply.json()["tokens"].clone();
    let first = &tokens[0];
    assert_eq!(first["positionLength"], 1);
    assert_eq!(first["keyword"], false);
    assert_eq!(first["bytes"], "YQ==");
    assert_eq!(tokens[3]["bytes"], "ZA==");
    assert!(first.get("position_increment").is_none());
}

// ---------------------------------------------------------------------------
// T079 — unknown analyzer / field / attribute refused by name
// ---------------------------------------------------------------------------

#[tokio::test]
async fn os_analyze_refuses_unknown_analyzer() {
    let lab = OsLab::boot().await;
    create_analysis_index(&lab).await;

    for path in ["/_analyze", "/analysis/_analyze"] {
        let reply = analyze(&lab, path, json!({"analyzer": "nope", "text": "x"})).await;
        assert_eq!(reply.status, 400, "{path}: {}", reply.text());
        assert_eq!(reply.error_type(), "illegal_argument_exception");
        assert!(
            reply.error_reason().contains("unknown analyzer [nope]"),
            "{path}: {}",
            reply.error_reason()
        );
    }

    let tokenizer = analyze(
        &lab,
        "/_analyze",
        json!({"tokenizer": "nope", "text": "x"}),
    )
    .await;
    assert_eq!(tokenizer.status, 400);
    assert!(
        tokenizer.error_reason().contains("unknown tokenizer [nope]"),
        "{}",
        tokenizer.error_reason()
    );

    let filter = analyze(
        &lab,
        "/_analyze",
        json!({"text": "x", "filter": ["nope"]}),
    )
    .await;
    assert_eq!(filter.status, 400);
    assert!(
        filter.error_reason().contains("unknown token filter [nope]"),
        "{}",
        filter.error_reason()
    );

    let field = analyze(
        &lab,
        "/analysis/_analyze",
        json!({"field": "absent", "text": "x"}),
    )
    .await;
    assert_eq!(field.status, 400);
    assert!(
        field.error_reason().contains("field [absent] is not mapped"),
        "{}",
        field.error_reason()
    );

    let attribute = analyze(
        &lab,
        "/_analyze",
        json!({"text": "x", "attributes": ["bogus"]}),
    )
    .await;
    assert_eq!(attribute.status, 400);
    assert!(
        attribute.error_reason().contains("unknown attribute [bogus]"),
        "{}",
        attribute.error_reason()
    );

    let both = analyze(
        &lab,
        "/_analyze",
        json!({"analyzer": "standard", "normalizer": "lowercase", "text": "x"}),
    )
    .await;
    assert_eq!(both.status, 400);
    assert!(
        both.error_reason().contains("either `analyzer` or `normalizer`"),
        "{}",
        both.error_reason()
    );
}

/// `T086`: offsets are a property of the analysed text, not a fixture.
///
/// For every standard-analyzer token the reported `[start_offset,
/// end_offset)` must be a real span of the input whose slice lowercases to the
/// token, spans must be ordered and non-overlapping, and positions must be
/// consecutive. The corpus is generated deterministically from a word list and
/// a separator list, so a regression in offset arithmetic fails on some member
/// even when the hand-written fixtures still match.
#[tokio::test]
async fn os_analyze_offsets_are_a_property_of_the_text() {
    let lab = OsLab::boot().await;
    let words = ["Alpha", "beta", "GAMMA2", "delta", "e1"];
    let separators = [" ", "  ", ", ", ". ", " - ", "\t"];
    for (index, word) in words.iter().enumerate() {
        for (round, separator) in separators.iter().enumerate() {
            let mut text = String::new();
            for repeat in 0..=index {
                if !text.is_empty() {
                    text.push_str(separator);
                }
                text.push_str(word);
            }
            text.push_str(separator);
            text.push_str(words[(index + round) % words.len()]);

            let reply = analyze(&lab, "/_analyze", json!({"text": text})).await;
            assert_eq!(reply.status, 200, "{text:?}: {}", reply.text());
            let tokens = reply.json()["tokens"]
                .as_array()
                .unwrap_or_else(|| panic!("tokens missing: {}", reply.text()))
                .clone();
            assert!(!tokens.is_empty(), "{text:?} produced no tokens");
            let mut previous_end = 0u64;
            let mut previous_position: Option<u64> = None;
            for token in &tokens {
                let term = token["token"].as_str().expect("token");
                let start = token["start_offset"].as_u64().expect("start_offset");
                let end = token["end_offset"].as_u64().expect("end_offset");
                assert!(start < end, "{text:?}: empty span for [{term}]");
                assert!(end as usize <= text.len(), "{text:?}: span past the text");
                assert!(
                    start >= previous_end,
                    "{text:?}: spans overlap or run backwards at [{term}]"
                );
                assert_eq!(
                    text[start as usize..end as usize].to_lowercase(),
                    term,
                    "{text:?}: slice does not spell the token"
                );
                previous_end = end;
                let position = token["position"].as_u64().expect("position");
                if let Some(previous) = previous_position {
                    assert_eq!(position, previous + 1, "{text:?}: positions must be consecutive");
                }
                previous_position = Some(position);
            }
        }
    }
}

// ---------------------------------------------------------------------------
// T246 — the language analyzers run their bounded Snowball stemmer; a language
// outside the implemented set is refused by name
// ---------------------------------------------------------------------------

/// Every served language analyzer stems a documented form through the real
/// `_analyze` route.
#[tokio::test]
async fn os_analyze_language_stemmers() {
    let lab = OsLab::boot().await;
    for (analyzer, text, expected) in [
        ("english", "running jumped", "run jump"),
        ("french", "petites", "petit"),
        ("german", "häuser", "häus"),
        ("spanish", "importantes", "import"),
        ("spanish", "aprovechamiento", "aprovech"),
        ("italian", "ragazzi", "ragazz"),
        ("russian", "машины", "машин"),
    ] {
        let reply = analyze(&lab, "/_analyze", json!({"analyzer": analyzer, "text": text})).await;
        assert_eq!(reply.status, 200, "{analyzer}: {}", reply.text());
        assert_eq!(
            terms(&reply).join(" "),
            expected,
            "{analyzer} on [{text}]: {}",
            reply.text()
        );
    }
}

/// A `stemmer` language this build does not implement is refused by name rather
/// than approximated, so `OS-D5-002` stays an honest `partial`.
#[tokio::test]
async fn os_probe_language_stemmer_gap() {
    let lab = OsLab::boot().await;
    let reply = analyze(
        &lab,
        "/_analyze",
        json!({
            "tokenizer": "whitespace",
            "filter": [{"stemmer": {"language": "swedish"}}],
            "text": "hästar"
        }),
    )
    .await;
    assert_eq!(reply.status, 400, "{}", reply.text());
    assert_eq!(reply.error_type(), "illegal_argument_exception", "{}", reply.text());
    assert!(reply.error_reason().contains("swedish"), "{}", reply.text());
}
