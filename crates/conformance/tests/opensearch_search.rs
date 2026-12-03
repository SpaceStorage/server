//! `023` T080–T086: lexical query depth, scoring depth and collection depth
//! over the live HTTP surface.
//!
//! Every case boots a fresh [`OsLab`] and drives the real router into the real
//! [`IndexEngine`]. The assertions read the JSON the engine returns, so a query
//! parsed but dropped during execution fails here.

#![cfg(feature = "opensearch")]

mod support;

use serde_json::{json, Value};

use support::os_live::{OsLab, Reply};

// ---------------------------------------------------------------------------
// Helpers
// ---------------------------------------------------------------------------

async fn create(lab: &OsLab, index: &str, properties: Value) -> Reply {
    lab.json(
        "PUT",
        &format!("/{index}"),
        &json!({
            "settings": { "number_of_replicas": 0 },
            "mappings": { "properties": properties }
        }),
    )
    .await
}

async fn create_with_settings(lab: &OsLab, index: &str, properties: Value, settings: Value) -> Reply {
    lab.json(
        "PUT",
        &format!("/{index}"),
        &json!({
            "settings": settings,
            "mappings": { "properties": properties }
        }),
    )
    .await
}

async fn create_plain(lab: &OsLab, index: &str) -> Reply {
    lab.request("PUT", &format!("/{index}")).await
}

async fn put_doc(lab: &OsLab, index: &str, id: &str, body: Value) -> Reply {
    lab.json("PUT", &format!("/{index}/_doc/{id}?refresh=true"), &body)
        .await
}

async fn search(lab: &OsLab, index: &str, body: Value) -> Reply {
    lab.json("POST", &format!("/{index}/_search"), &body).await
}

fn total(reply: &Reply) -> u64 {
    reply.json()["hits"]["total"]["value"]
        .as_u64()
        .unwrap_or_else(|| panic!("hits.total.value missing: {}", reply.text()))
}

fn relation(reply: &Reply) -> String {
    reply.json()["hits"]["total"]["relation"]
        .as_str()
        .unwrap_or("")
        .to_string()
}

fn hits(reply: &Reply) -> Vec<Value> {
    reply.json()["hits"]["hits"]
        .as_array()
        .unwrap_or_else(|| panic!("hits.hits missing: {}", reply.text()))
        .clone()
}

fn ids(reply: &Reply) -> Vec<String> {
    hits(reply)
        .iter()
        .map(|hit| hit["_id"].as_str().expect("_id").to_string())
        .collect()
}

fn sorted_ids(reply: &Reply) -> Vec<String> {
    let mut ids = ids(reply);
    ids.sort();
    ids
}

fn score_of(reply: &Reply, id: &str) -> f64 {
    hits(reply)
        .iter()
        .find(|hit| hit["_id"] == id)
        .and_then(|hit| hit["_score"].as_f64())
        .unwrap_or_else(|| panic!("no hit [{id}]: {}", reply.text()))
}

// ---------------------------------------------------------------------------
// T080/T082 — lexical query depth
// ---------------------------------------------------------------------------

#[tokio::test]
async fn os_search_multi_match_best_fields() {
    let lab = OsLab::boot().await;
    assert_eq!(
        create(
            &lab,
            "mm",
            json!({ "title": { "type": "text" }, "body": { "type": "text" } })
        )
        .await
        .status,
        200
    );
    for (id, title, body) in [
        ("1", "quick fox", "quiet"),
        ("2", "quiet", "quick fox"),
    ] {
        assert_eq!(
            put_doc(&lab, "mm", id, json!({ "title": title, "body": body }))
                .await
                .status,
            201
        );
    }

    let reply = search(
        &lab,
        "mm",
        json!({
            "query": {
                "multi_match": {
                    "query": "quick",
                    "fields": ["title^2", "body"],
                    "type": "best_fields",
                    "tie_breaker": 0.3
                }
            }
        }),
    )
    .await;
    assert_eq!(reply.status, 200, "{}", reply.text());
    assert_eq!(total(&reply), 2);
    assert_eq!(ids(&reply)[0], "1", "the ^2 title field must win");

    let reply = search(
        &lab,
        "mm",
        json!({
            "query": {
                "multi_match": {
                    "query": "quick fox",
                    "fields": ["title", "body"],
                    "type": "phrase"
                }
            }
        }),
    )
    .await;
    assert_eq!(reply.status, 200, "{}", reply.text());
    assert_eq!(total(&reply), 2, "phrase multi_match must check adjacency");
}

#[tokio::test]
async fn os_search_query_string_operators() {
    let lab = OsLab::boot().await;
    assert_eq!(
        create(
            &lab,
            "qs",
            json!({ "tag": { "type": "keyword" }, "n": { "type": "integer" } })
        )
        .await
        .status,
        200
    );
    assert_eq!(
        put_doc(&lab, "qs", "1", json!({ "tag": "open", "n": 1 }))
            .await
            .status,
        201
    );
    assert_eq!(
        put_doc(&lab, "qs", "2", json!({ "tag": "closed", "n": 2 }))
            .await
            .status,
        201
    );

    for (query, expected) in [
        ("tag:open AND n:1", vec!["1"]),
        ("tag:open OR tag:closed", vec!["1", "2"]),
        ("NOT tag:open", vec!["2"]),
        ("tag:open AND NOT n:2", vec!["1"]),
        ("+tag:closed -n:1", vec!["2"]),
    ] {
        let reply = search(
            &lab,
            "qs",
            json!({ "query": { "query_string": { "query": query } } }),
        )
        .await;
        assert_eq!(reply.status, 200, "{query}: {}", reply.text());
        assert_eq!(sorted_ids(&reply), expected, "{query}");
    }
}

#[tokio::test]
async fn os_search_query_string_phrase_and_range() {
    let lab = OsLab::boot().await;
    assert_eq!(
        create(
            &lab,
            "qsp",
            json!({ "title": { "type": "text" }, "n": { "type": "integer" } })
        )
        .await
        .status,
        200
    );
    for n in 1..=3 {
        assert_eq!(
            put_doc(
                &lab,
                "qsp",
                &n.to_string(),
                json!({ "title": "quick brown fox", "n": n })
            )
            .await
            .status,
            201
        );
    }

    let reply = search(
        &lab,
        "qsp",
        json!({ "query": { "query_string": { "query": "title:\"quick brown\"" } } }),
    )
    .await;
    assert_eq!(reply.status, 200, "{}", reply.text());
    assert_eq!(total(&reply), 3);

    let reply = search(
        &lab,
        "qsp",
        json!({ "query": { "query_string": { "query": "title:\"brown quick\"" } } }),
    )
    .await;
    assert_eq!(total(&reply), 0, "phrase order must be respected");

    let reply = search(
        &lab,
        "qsp",
        json!({ "query": { "query_string": { "query": "n:[2 TO 3]" } } }),
    )
    .await;
    assert_eq!(reply.status, 200, "{}", reply.text());
    assert_eq!(sorted_ids(&reply), vec!["2", "3"]);

    let reply = search(
        &lab,
        "qsp",
        json!({ "query": { "query_string": { "query": "n:{2 TO 3]" } } }),
    )
    .await;
    assert_eq!(sorted_ids(&reply), vec!["3"], "an exclusive lower bound excludes 2");
}

#[tokio::test]
async fn os_search_simple_query_string() {
    let lab = OsLab::boot().await;
    assert_eq!(
        create(
            &lab,
            "sqs",
            json!({ "tag": { "type": "keyword" }, "n": { "type": "integer" } })
        )
        .await
        .status,
        200
    );
    assert_eq!(
        put_doc(&lab, "sqs", "1", json!({ "tag": "open", "n": 1 }))
            .await
            .status,
        201
    );
    assert_eq!(
        put_doc(&lab, "sqs", "2", json!({ "tag": "closed", "n": 2 }))
            .await
            .status,
        201
    );

    let reply = search(
        &lab,
        "sqs",
        json!({ "query": { "simple_query_string": { "query": "open | closed" } } }),
    )
    .await;
    assert_eq!(reply.status, 200, "{}", reply.text());
    assert_eq!(total(&reply), 2);

    let reply = search(
        &lab,
        "sqs",
        json!({ "query": { "simple_query_string": { "query": "+open +n:1" } } }),
    )
    .await;
    assert_eq!(sorted_ids(&reply), vec!["1"]);

    let reply = search(
        &lab,
        "sqs",
        json!({ "query": { "simple_query_string": { "query": "closed -n:1" } } }),
    )
    .await;
    assert_eq!(sorted_ids(&reply), vec!["2"]);
}

#[tokio::test]
async fn os_search_match_bool_prefix() {
    let lab = OsLab::boot().await;
    assert_eq!(
        create(&lab, "mbp", json!({ "title": { "type": "text" } }))
            .await
            .status,
        200
    );
    assert_eq!(
        put_doc(&lab, "mbp", "1", json!({ "title": "quick brown fox" }))
            .await
            .status,
        201
    );

    let reply = search(
        &lab,
        "mbp",
        json!({ "query": { "match_bool_prefix": { "title": "quick bro" } } }),
    )
    .await;
    assert_eq!(reply.status, 200, "{}", reply.text());
    assert_eq!(total(&reply), 1);

    let reply = search(
        &lab,
        "mbp",
        json!({
            "query": {
                "match_bool_prefix": { "title": { "query": "quick zzz", "operator": "and" } }
            }
        }),
    )
    .await;
    assert_eq!(total(&reply), 0);
}

#[tokio::test]
async fn os_search_match_phrase_prefix() {
    let lab = OsLab::boot().await;
    assert_eq!(
        create(&lab, "mpp", json!({ "title": { "type": "text" } }))
            .await
            .status,
        200
    );
    assert_eq!(
        put_doc(&lab, "mpp", "1", json!({ "title": "quick brown fox" }))
            .await
            .status,
        201
    );

    let reply = search(
        &lab,
        "mpp",
        json!({ "query": { "match_phrase_prefix": { "title": "quick bro" } } }),
    )
    .await;
    assert_eq!(reply.status, 200, "{}", reply.text());
    assert_eq!(total(&reply), 1);

    let reply = search(
        &lab,
        "mpp",
        json!({ "query": { "match_phrase_prefix": { "title": "brown qu" } } }),
    )
    .await;
    assert_eq!(total(&reply), 0, "adjacency order must be respected");
}

#[tokio::test]
async fn os_search_wildcard() {
    let lab = OsLab::boot().await;
    assert_eq!(
        create(&lab, "wc", json!({ "tag": { "type": "keyword" } }))
            .await
            .status,
        200
    );
    for (id, tag) in [("1", "alpha"), ("2", "alpine"), ("3", "beta")] {
        assert_eq!(
            put_doc(&lab, "wc", id, json!({ "tag": tag })).await.status,
            201
        );
    }

    let reply = search(
        &lab,
        "wc",
        json!({ "query": { "wildcard": { "tag": "al*" } } }),
    )
    .await;
    assert_eq!(reply.status, 200, "{}", reply.text());
    assert_eq!(sorted_ids(&reply), vec!["1", "2"]);

    let reply = search(
        &lab,
        "wc",
        json!({ "query": { "wildcard": { "tag": "?lpha" } } }),
    )
    .await;
    assert_eq!(sorted_ids(&reply), vec!["1"]);

    // A wildcard score is the clause boost, constant across matches.
    let reply = search(
        &lab,
        "wc",
        json!({ "query": { "wildcard": { "tag": { "value": "al*", "boost": 3.0 } } } }),
    )
    .await;
    assert!((score_of(&reply, "1") - 3.0).abs() < 1e-6, "{}", reply.text());
}

#[tokio::test]
async fn os_search_regexp_anchored() {
    let lab = OsLab::boot().await;
    assert_eq!(
        create(&lab, "re", json!({ "tag": { "type": "keyword" } }))
            .await
            .status,
        200
    );
    for (id, tag) in [("1", "alpha"), ("2", "alphabet"), ("3", "beta")] {
        assert_eq!(
            put_doc(&lab, "re", id, json!({ "tag": tag })).await.status,
            201
        );
    }

    let reply = search(
        &lab,
        "re",
        json!({ "query": { "regexp": { "tag": "alph.*" } } }),
    )
    .await;
    assert_eq!(reply.status, 200, "{}", reply.text());
    assert_eq!(sorted_ids(&reply), vec!["1", "2"]);

    let reply = search(
        &lab,
        "re",
        json!({ "query": { "regexp": { "tag": "lpha" } } }),
    )
    .await;
    assert_eq!(total(&reply), 0, "regexp must be anchored");

    let reply = search(
        &lab,
        "re",
        json!({ "query": { "regexp": { "tag": "(" } } }),
    )
    .await;
    assert_eq!(reply.status, 400, "{}", reply.text());
    assert_eq!(reply.error_type(), "parsing_exception");
}

#[tokio::test]
async fn os_search_fuzzy_levenshtein() {
    let lab = OsLab::boot().await;
    assert_eq!(
        create(
            &lab,
            "fz",
            json!({ "title": { "type": "text" }, "tag": { "type": "keyword" } })
        )
        .await
        .status,
        200
    );
    assert_eq!(
        put_doc(&lab, "fz", "1", json!({ "title": "quick fox", "tag": "colour" }))
            .await
            .status,
        201
    );
    assert_eq!(
        put_doc(&lab, "fz", "2", json!({ "title": "slow fox", "tag": "color" }))
            .await
            .status,
        201
    );

    let reply = search(
        &lab,
        "fz",
        json!({
            "query": {
                "fuzzy": { "title": { "value": "quikc", "fuzziness": "AUTO" } }
            }
        }),
    )
    .await;
    assert_eq!(reply.status, 200, "{}", reply.text());
    assert_eq!(sorted_ids(&reply), vec!["1"], "a transposition is one edit");

    let reply = search(
        &lab,
        "fz",
        json!({
            "query": {
                "fuzzy": { "tag": { "value": "color", "fuzziness": 1 } }
            }
        }),
    )
    .await;
    assert_eq!(sorted_ids(&reply), vec!["1", "2"]);

    let reply = search(
        &lab,
        "fz",
        json!({
            "query": {
                "fuzzy": { "tag": { "value": "zzzz", "fuzziness": 1 } }
            }
        }),
    )
    .await;
    assert_eq!(total(&reply), 0);
}

#[tokio::test]
async fn os_search_dis_max_tie_breaker() {
    let lab = OsLab::boot().await;
    assert_eq!(
        create(&lab, "dm", json!({ "title": { "type": "text" } }))
            .await
            .status,
        200
    );
    for (id, title) in [("1", "quick"), ("2", "quick fox")] {
        assert_eq!(
            put_doc(&lab, "dm", id, json!({ "title": title }))
                .await
                .status,
            201
        );
    }

    let reply = search(
        &lab,
        "dm",
        json!({
            "query": {
                "dis_max": {
                    "queries": [
                        { "match": { "title": "quick" } },
                        { "match": { "title": "fox" } }
                    ],
                    "tie_breaker": 0.5
                }
            }
        }),
    )
    .await;
    assert_eq!(reply.status, 200, "{}", reply.text());
    assert_eq!(ids(&reply), vec!["2", "1"]);
    assert!(
        score_of(&reply, "2") > score_of(&reply, "1"),
        "the tie-breaker must raise the doc that matches both clauses"
    );
}

#[tokio::test]
async fn os_search_boosting_negative() {
    let lab = OsLab::boot().await;
    assert_eq!(
        create(&lab, "bst", json!({ "title": { "type": "text" } }))
            .await
            .status,
        200
    );
    for (id, title) in [("1", "quick fox"), ("2", "quick dog")] {
        assert_eq!(
            put_doc(&lab, "bst", id, json!({ "title": title }))
                .await
                .status,
            201
        );
    }

    let reply = search(
        &lab,
        "bst",
        json!({
            "query": {
                "boosting": {
                    "positive": { "match": { "title": "quick" } },
                    "negative": { "match": { "title": "dog" } },
                    "negative_boost": 0.1
                }
            }
        }),
    )
    .await;
    assert_eq!(reply.status, 200, "{}", reply.text());
    assert_eq!(total(&reply), 2);
    assert!(
        score_of(&reply, "2") < score_of(&reply, "1"),
        "the negative clause must lower its document's score"
    );
}

#[tokio::test]
async fn os_search_minimum_should_match() {
    let lab = OsLab::boot().await;
    assert_eq!(
        create(&lab, "msm", json!({ "title": { "type": "text" } }))
            .await
            .status,
        200
    );
    for (id, title) in [
        ("1", "alpha beta gamma"),
        ("2", "alpha"),
        ("3", "alpha beta"),
    ] {
        assert_eq!(
            put_doc(&lab, "msm", id, json!({ "title": title }))
                .await
                .status,
            201
        );
    }

    let clauses = json!([
        { "match": { "title": "alpha" } },
        { "match": { "title": "beta" } },
        { "match": { "title": "gamma" } }
    ]);
    for (minimum, expected) in [
        (json!(2), vec!["1", "3"]),
        (json!("-1"), vec!["1", "3"]),
        (json!("50%"), vec!["1", "2", "3"]),
        (json!("2<75%"), vec!["1", "3"]),
    ] {
        let reply = search(
            &lab,
            "msm",
            json!({
                "query": {
                    "bool": { "should": clauses, "minimum_should_match": minimum }
                }
            }),
        )
        .await;
        assert_eq!(reply.status, 200, "{minimum}: {}", reply.text());
        assert_eq!(sorted_ids(&reply), expected, "minimum_should_match {minimum}");
    }
}

#[tokio::test]
async fn os_search_bm25_term_frequency_monotonic() {
    let lab = OsLab::boot().await;
    assert_eq!(
        create(&lab, "bmm", json!({ "title": { "type": "text" } }))
            .await
            .status,
        200
    );
    // Same document length, same indexed term, different term frequency: BM25
    // must rank the more frequent term strictly higher. A shorter document
    // containing the term must also outscore a longer one at equal frequency
    // (the `b` / length normalisation).
    for (id, body) in [
        ("one", json!({ "title": "quick a a a" })),
        ("three", json!({ "title": "quick quick quick a" })),
        ("long", json!({ "title": "quick a a a a a a a a a a a a a a a a a a a a" })),
    ] {
        assert_eq!(put_doc(&lab, "bmm", id, body).await.status, 201);
    }

    let reply = search(&lab, "bmm", json!({ "query": { "match": { "title": "quick" } } })).await;
    assert_eq!(reply.status, 200, "{}", reply.text());
    assert!(
        score_of(&reply, "three") > score_of(&reply, "one"),
        "higher term frequency must score higher: {} vs {}",
        score_of(&reply, "three"),
        score_of(&reply, "one")
    );
    assert!(
        score_of(&reply, "one") > score_of(&reply, "long"),
        "equal frequency in a longer field must score lower: {} vs {}",
        score_of(&reply, "one"),
        score_of(&reply, "long")
    );
}

#[tokio::test]
async fn os_search_bm25_similarity_settings() {
    let lab = OsLab::boot().await;
    assert_eq!(
        create(&lab, "bm-default", json!({ "title": { "type": "text" } }))
            .await
            .status,
        200
    );
    assert_eq!(
        create_with_settings(
            &lab,
            "bm-custom",
            json!({ "title": { "type": "text" } }),
            json!({
                "number_of_replicas": 0,
                "index": { "similarity": { "default": { "type": "BM25", "bm25": { "k1": 0.1, "b": 0.0 } } } }
            })
        )
        .await
        .status,
        200
    );
    for index in ["bm-default", "bm-custom"] {
        assert_eq!(
            put_doc(&lab, index, "1", json!({ "title": "quick quick quick fox" }))
                .await
                .status,
            201
        );
    }
    let body = json!({ "query": { "match": { "title": "quick fox" } } });
    let default = search(&lab, "bm-default", body.clone()).await;
    let custom = search(&lab, "bm-custom", body).await;
    assert_eq!(default.status, 200, "{}", default.text());
    assert_eq!(custom.status, 200, "{}", custom.text());
    assert!(
        (score_of(&default, "1") - score_of(&custom, "1")).abs() > 1e-6,
        "k1/b must change the score: {} vs {}",
        score_of(&default, "1"),
        score_of(&custom, "1")
    );

    assert_eq!(
        create_with_settings(
            &lab,
            "bm-scripted",
            json!({ "title": { "type": "text" } }),
            json!({
                "number_of_replicas": 0,
                "index": { "similarity": { "default": { "type": "scripted" } } }
            })
        )
        .await
        .status,
        200
    );
    let reply = search(
        &lab,
        "bm-scripted",
        json!({ "query": { "match_all": {} } }),
    )
    .await;
    assert_eq!(reply.status, 400, "{}", reply.text());
    assert_eq!(reply.error_type(), "unsupported_operation");
    assert!(reply.error_reason().contains("scripted"), "{}", reply.text());
}

// ---------------------------------------------------------------------------
// T084 — collection depth
// ---------------------------------------------------------------------------

#[tokio::test]
async fn os_search_sort_modes_and_missing() {
    let lab = OsLab::boot().await;
    assert_eq!(
        create(&lab, "srt", json!({ "n": { "type": "integer" } }))
            .await
            .status,
        200
    );
    for (id, body) in [
        ("1", json!({ "n": 1 })),
        ("2", json!({ "n": 3 })),
        ("3", json!({ "n": 2 })),
        ("4", json!({})),
    ] {
        assert_eq!(put_doc(&lab, "srt", id, body).await.status, 201);
    }

    let reply = search(
        &lab,
        "srt",
        json!({
            "query": { "match_all": {} },
            "sort": [{ "n": { "order": "desc", "mode": "max", "missing": 0 } }]
        }),
    )
    .await;
    assert_eq!(reply.status, 200, "{}", reply.text());
    assert_eq!(ids(&reply), vec!["2", "3", "1", "4"]);

    let reply = search(
        &lab,
        "srt",
        json!({
            "query": { "match_all": {} },
            "sort": [{ "n": { "order": "asc", "missing": "_first" } }]
        }),
    )
    .await;
    assert_eq!(ids(&reply), vec!["4", "1", "3", "2"]);

    let reply = search(
        &lab,
        "srt",
        json!({
            "query": { "match_all": {} },
            "sort": [{ "n": { "order": "asc", "mode": "avg" } }]
        }),
    )
    .await;
    assert_eq!(ids(&reply), vec!["1", "3", "2", "4"]);
}

#[tokio::test]
async fn os_search_search_after_pagination() {
    let lab = OsLab::boot().await;
    assert_eq!(
        create(&lab, "sa", json!({ "n": { "type": "integer" } }))
            .await
            .status,
        200
    );
    for n in 1..=5 {
        assert_eq!(
            put_doc(&lab, "sa", &n.to_string(), json!({ "n": n }))
                .await
                .status,
            201
        );
    }

    let mut seen = Vec::new();
    let mut marker: Option<Value> = None;
    for _ in 0..3 {
        let mut body = json!({
            "query": { "match_all": {} },
            "size": 2,
            "sort": [{ "n": { "order": "asc" } }]
        });
        if let Some(marker) = &marker {
            body["search_after"] = marker.clone();
        }
        let reply = search(&lab, "sa", body).await;
        assert_eq!(reply.status, 200, "{}", reply.text());
        assert_eq!(total(&reply), 5, "search_after must not narrow hits.total");
        let page = hits(&reply);
        seen.extend(page.iter().map(|hit| hit["_id"].as_str().unwrap().to_string()));
        marker = page.last().map(|hit| hit["sort"].clone());
        if page.is_empty() {
            break;
        }
    }
    seen.sort();
    assert_eq!(seen, vec!["1", "2", "3", "4", "5"], "pages must be disjoint and complete");
}

#[tokio::test]
async fn os_search_track_total_hits() {
    let lab = OsLab::boot().await;
    assert_eq!(
        create(&lab, "tth", json!({ "n": { "type": "integer" } }))
            .await
            .status,
        200
    );
    for n in 1..=3 {
        assert_eq!(
            put_doc(&lab, "tth", &n.to_string(), json!({ "n": n }))
                .await
                .status,
            201
        );
    }

    let reply = search(&lab, "tth", json!({ "query": { "match_all": {} } })).await;
    assert_eq!((total(&reply), relation(&reply)), (3, "eq".to_string()));

    let reply = search(
        &lab,
        "tth",
        json!({ "query": { "match_all": {} }, "size": 1, "track_total_hits": false }),
    )
    .await;
    assert_eq!(relation(&reply), "gte", "{}", reply.text());
    assert_eq!(total(&reply), 1);

    let reply = search(
        &lab,
        "tth",
        json!({ "query": { "match_all": {} }, "size": 3, "track_total_hits": 2 }),
    )
    .await;
    assert_eq!((total(&reply), relation(&reply)), (2, "gte".to_string()));

    let reply = search(
        &lab,
        "tth",
        json!({ "query": { "match_all": {} }, "size": 3, "track_total_hits": 10 }),
    )
    .await;
    assert_eq!((total(&reply), relation(&reply)), (3, "eq".to_string()));
}

#[tokio::test]
async fn os_search_terminate_after() {
    let lab = OsLab::boot().await;
    assert_eq!(
        create(&lab, "term", json!({ "n": { "type": "integer" } }))
            .await
            .status,
        200
    );
    for n in 1..=3 {
        assert_eq!(
            put_doc(&lab, "term", &n.to_string(), json!({ "n": n }))
                .await
                .status,
            201
        );
    }

    let reply = search(
        &lab,
        "term",
        json!({ "query": { "match_all": {} }, "terminate_after": 1 }),
    )
    .await;
    assert_eq!(reply.status, 200, "{}", reply.text());
    assert_eq!(hits(&reply).len(), 1);
    assert_eq!(reply.json()["terminated_early"], true);

    let reply = search(&lab, "term", json!({ "query": { "match_all": {} } })).await;
    assert_eq!(hits(&reply).len(), 3);
    assert_eq!(reply.json()["terminated_early"], false);
}

// ---------------------------------------------------------------------------
// T085 — `_update_by_query` with the full query set and `_source`
// ---------------------------------------------------------------------------

#[tokio::test]
async fn os_search_update_by_query_full_query() {
    let lab = OsLab::boot().await;
    assert_eq!(
        create(
            &lab,
            "ubq",
            json!({ "tag": { "type": "keyword" }, "title": { "type": "text" } })
        )
        .await
        .status,
        200
    );
    for (id, tag, title) in [
        ("1", "keep", "quick fox"),
        ("2", "drop", "quick dog"),
        ("3", "keep", "slow fox"),
    ] {
        assert_eq!(
            put_doc(&lab, "ubq", id, json!({ "tag": tag, "title": title }))
                .await
                .status,
            201
        );
    }

    let reply = lab
        .json(
            "POST",
            "/ubq/_update_by_query",
            &json!({ "query": { "query_string": { "query": "tag:keep AND NOT title:slow" } } }),
        )
        .await;
    assert_eq!(reply.status, 200, "{}", reply.text());
    assert_eq!(reply.json()["updated"], 1, "{}", reply.text());
    assert_eq!(reply.json()["total"], 1);

    let reply = lab
        .json(
            "POST",
            "/ubq/_update_by_query",
            &json!({
                "query": { "multi_match": { "query": "dog", "fields": ["title"] } }
            }),
        )
        .await;
    assert_eq!(reply.status, 200, "{}", reply.text());
    assert_eq!(reply.json()["updated"], 1);

    let reply = lab
        .json(
            "POST",
            "/ubq/_update_by_query",
            &json!({ "query": { "match_all": {} }, "script": { "source": "ctx._source.x = 1" } }),
        )
        .await;
    assert_eq!(reply.status, 400, "{}", reply.text());
    assert!(reply.error_reason().contains("script"), "{}", reply.text());
}

#[tokio::test]
async fn os_search_update_by_query_source_filter() {
    let lab = OsLab::boot().await;
    assert_eq!(
        create(
            &lab,
            "ubqs",
            json!({ "title": { "type": "keyword" }, "secret": { "type": "keyword" } })
        )
        .await
        .status,
        200
    );
    assert_eq!(
        put_doc(&lab, "ubqs", "1", json!({ "title": "kept", "secret": "hidden" }))
            .await
            .status,
        201
    );

    let reply = lab
        .json(
            "POST",
            "/ubqs/_update_by_query",
            &json!({
                "query": { "match_all": {} },
                "_source": { "excludes": ["secret"] }
            }),
        )
        .await;
    assert_eq!(reply.status, 200, "{}", reply.text());
    assert_eq!(reply.json()["updated"], 1);

    let reply = lab.request("GET", "/ubqs/_doc/1").await;
    assert_eq!(reply.status, 200, "{}", reply.text());
    let source = &reply.json()["_source"];
    assert_eq!(source["title"], "kept");
    assert!(source.get("secret").is_none(), "excluded field survived: {source}");

    let reply = lab
        .json(
            "POST",
            "/ubqs/_update_by_query",
            &json!({ "query": { "match_all": {} }, "_source": false }),
        )
        .await;
    assert_eq!(reply.status, 400, "{}", reply.text());
    assert!(reply.error_reason().contains("_source"), "{}", reply.text());
}

// ---------------------------------------------------------------------------
// T080/T081 — refusals by name, each citing its matrix row
// ---------------------------------------------------------------------------

async fn refused_query(lab: &OsLab, index: &str, query: Value, row: &str) {
    let reply = search(lab, index, json!({ "query": query })).await;
    assert_eq!(reply.status, 400, "{}", reply.text());
    assert_eq!(reply.error_type(), "unsupported_operation", "{}", reply.text());
    assert!(
        reply.error_reason().contains(row),
        "refusal must cite {row}: {}",
        reply.text()
    );
}

#[tokio::test]
async fn os_probe_function_score() {
    let lab = OsLab::boot().await;
    assert_eq!(
        create(&lab, "pfs", json!({ "title": { "type": "text" } }))
            .await
            .status,
        200
    );
    refused_query(
        &lab,
        "pfs",
        json!({ "function_score": { "query": { "match_all": {} } } }),
        "OS-D6-024",
    )
    .await;
}

#[tokio::test]
async fn os_probe_parent_id() {
    let lab = OsLab::boot().await;
    assert_eq!(
        create(&lab, "ppi", json!({ "title": { "type": "text" } }))
            .await
            .status,
        200
    );
    refused_query(&lab, "ppi", json!({ "parent_id": { "id": "1" } }), "OS-D6-025").await;
}

#[tokio::test]
async fn os_probe_geo_query() {
    let lab = OsLab::boot().await;
    assert_eq!(
        create(&lab, "pgeo", json!({ "title": { "type": "text" } }))
            .await
            .status,
        200
    );
    refused_query(
        &lab,
        "pgeo",
        json!({ "geo_distance": { "distance": "10km", "pin": { "lat": 1, "lon": 2 } } }),
        "OS-D6-026",
    )
    .await;
}

#[tokio::test]
async fn os_probe_span_query() {
    let lab = OsLab::boot().await;
    assert_eq!(
        create(&lab, "pspan", json!({ "title": { "type": "text" } }))
            .await
            .status,
        200
    );
    refused_query(
        &lab,
        "pspan",
        json!({ "span_term": { "title": "quick" } }),
        "OS-D6-027",
    )
    .await;
}

#[tokio::test]
async fn os_probe_more_like_this() {
    let lab = OsLab::boot().await;
    assert_eq!(
        create(&lab, "pmlt", json!({ "title": { "type": "text" } }))
            .await
            .status,
        200
    );
    refused_query(
        &lab,
        "pmlt",
        json!({ "more_like_this": { "fields": ["title"], "like": "quick" } }),
        "OS-D6-028",
    )
    .await;
}

#[tokio::test]
async fn os_probe_nested_query() {
    let lab = OsLab::boot().await;
    assert_eq!(
        create(&lab, "pnest", json!({ "title": { "type": "text" } }))
            .await
            .status,
        200
    );
    for (query, row) in [
        (
            json!({ "nested": { "path": "author", "query": { "match_all": {} } } }),
            "OS-D6-043",
        ),
        (
            json!({ "has_child": { "type": "child", "query": { "match_all": {} } } }),
            "OS-D6-043",
        ),
        (
            json!({ "has_parent": { "parent_type": "parent", "query": { "match_all": {} } } }),
            "OS-D6-043",
        ),
    ] {
        refused_query(&lab, "pnest", query, row).await;
    }
}

async fn refused_body(lab: &OsLab, index: &str, body: Value, row: &str) {
    let reply = search(lab, index, body).await;
    assert_eq!(reply.status, 400, "{}", reply.text());
    assert!(
        reply.error_reason().contains(row),
        "refusal must cite {row}: {}",
        reply.text()
    );
}

#[tokio::test]
async fn os_probe_collapse() {
    let lab = OsLab::boot().await;
    assert_eq!(
        create(&lab, "pcoll", json!({ "tag": { "type": "keyword" } }))
            .await
            .status,
        200
    );
    refused_body(
        &lab,
        "pcoll",
        json!({ "query": { "match_all": {} }, "collapse": { "field": "tag" } }),
        "OS-D6-044",
    )
    .await;
}

#[tokio::test]
async fn os_probe_rescore() {
    let lab = OsLab::boot().await;
    assert_eq!(
        create(&lab, "presc", json!({ "tag": { "type": "keyword" } }))
            .await
            .status,
        200
    );
    refused_body(
        &lab,
        "presc",
        json!({
            "query": { "match_all": {} },
            "rescore": { "query": { "rescore_query": { "match_all": {} } } }
        }),
        "OS-D6-045",
    )
    .await;
}

#[tokio::test]
async fn os_probe_highlight() {
    let lab = OsLab::boot().await;
    assert_eq!(
        create(&lab, "phl", json!({ "title": { "type": "text" } }))
            .await
            .status,
        200
    );
    refused_body(
        &lab,
        "phl",
        json!({ "query": { "match_all": {} }, "highlight": { "fields": { "title": {} } } }),
        "OS-D6-046",
    )
    .await;
}

#[tokio::test]
async fn os_probe_profile() {
    let lab = OsLab::boot().await;
    assert_eq!(
        create(&lab, "pprof", json!({ "title": { "type": "text" } }))
            .await
            .status,
        200
    );
    refused_body(
        &lab,
        "pprof",
        json!({ "query": { "match_all": {} }, "profile": true }),
        "OS-D6-047",
    )
    .await;
}

#[tokio::test]
async fn os_probe_runtime_mappings() {
    let lab = OsLab::boot().await;
    assert_eq!(
        create(&lab, "prtm", json!({ "title": { "type": "text" } }))
            .await
            .status,
        200
    );
    refused_body(
        &lab,
        "prtm",
        json!({
            "query": { "match_all": {} },
            "runtime_mappings": { "day": { "type": "keyword" } }
        }),
        "OS-D6-048",
    )
    .await;
}

#[tokio::test]
async fn os_probe_search_pipeline() {
    let lab = OsLab::boot().await;
    assert_eq!(
        create(&lab, "ppipe", json!({ "title": { "type": "text" } }))
            .await
            .status,
        200
    );

    // `_none` and the empty value are accepted.
    for value in ["", "_none"] {
        let reply = lab
            .json(
                "POST",
                &format!("/ppipe/_search?search_pipeline={value}"),
                &json!({ "query": { "match_all": {} } }),
            )
            .await;
        assert_eq!(reply.status, 200, "{value}: {}", reply.text());
    }

    let reply = lab
        .json(
            "POST",
            "/ppipe/_search?search_pipeline=pipe-1",
            &json!({ "query": { "match_all": {} } }),
        )
        .await;
    // From Increment 11 a named pipeline is real: an unknown id is a 404 that
    // names the id, exactly like an unknown index (`FR-OS-1501`).
    assert_eq!(reply.status, 404, "{}", reply.text());
    assert!(reply.error_reason().contains("pipe-1"), "{}", reply.text());
    assert!(
        reply.error_reason().contains("search pipeline"),
        "{}",
        reply.text()
    );

    // The CRUD surface is real too; a missing id is the same 404.
    let reply = lab.request("GET", "/_search/pipeline/pipe-1").await;
    assert_eq!(reply.status, 404, "{}", reply.text());
    assert!(reply.error_reason().contains("pipe-1"), "{}", reply.text());
    let reply = lab.request("GET", "/_search/pipeline").await;
    assert_eq!(reply.status, 200, "{}", reply.text());
}

// ---------------------------------------------------------------------------
// T239 — point-in-time and scroll contexts
// ---------------------------------------------------------------------------

#[tokio::test]
async fn os_scroll_pages_and_pit_snapshot() {
    let lab = OsLab::boot().await;
    assert_eq!(
        create(&lab, "sc", json!({ "n": { "type": "integer" } }))
            .await
            .status,
        200
    );
    for n in 1..=5 {
        assert_eq!(
            put_doc(&lab, "sc", &n.to_string(), json!({ "n": n }))
                .await
                .status,
            201
        );
    }

    // A PIT pins the generation: `search_after` and aggregations both read it.
    let opened = lab
        .json("POST", "/sc/_pit?keep_alive=1m", &json!({}))
        .await;
    assert_eq!(opened.status, 200, "{}", opened.text());
    let pit_id = opened.json()["id"].as_str().expect("pit id").to_string();

    let first = lab
        .json(
            "POST",
            "/_search",
            &json!({
                "pit": { "id": pit_id, "keep_alive": "1m" },
                "size": 2,
                "sort": [{ "n": { "order": "asc" } }],
                "aggs": { "counted": { "value_count": { "field": "n" } } }
            }),
        )
        .await;
    assert_eq!(first.status, 200, "{}", first.text());
    assert_eq!(first.json()["pit_id"].as_str(), Some(pit_id.as_str()));
    assert_eq!(total(&first), 5);
    assert_eq!(first.json()["aggregations"]["counted"]["value"], json!(5.0));
    assert_eq!(ids(&first), vec!["1".to_string(), "2".to_string()]);

    let marker = hits(&first)
        .last()
        .map(|hit| hit["sort"].clone())
        .expect("sort marker");
    let second = lab
        .json(
            "POST",
            "/_search",
            &json!({
                "pit": { "id": pit_id, "keep_alive": "1m" },
                "size": 2,
                "sort": [{ "n": { "order": "asc" } }],
                "search_after": marker,
                "aggs": { "counted": { "value_count": { "field": "n" } } }
            }),
        )
        .await;
    assert_eq!(second.status, 200, "{}", second.text());
    assert_eq!(ids(&second), vec!["3".to_string(), "4".to_string()]);
    assert_eq!(
        second.json()["aggregations"]["counted"]["value"], json!(5.0),
        "aggregations must still see the whole pinned generation"
    );

    // A write after the PIT is invisible inside it but visible in a live search.
    assert_eq!(
        put_doc(&lab, "sc", "6", json!({ "n": 6 })).await.status,
        201
    );
    let pinned = lab
        .json(
            "POST",
            "/_search",
            &json!({ "pit": { "id": pit_id }, "size": 0 }),
        )
        .await;
    assert_eq!(pinned.status, 200, "{}", pinned.text());
    assert_eq!(total(&pinned), 5);
    assert_eq!(total(&search(&lab, "sc", json!({ "size": 0 })).await), 6);

    // Closing the PIT releases it; a later search names the missing context.
    let closed = lab
        .json("DELETE", "/_pit", &json!({ "pit_id": pit_id.clone() }))
        .await;
    assert_eq!(closed.status, 200, "{}", closed.text());
    assert_eq!(closed.json()["num_freed"], 1);
    let gone = lab
        .json(
            "POST",
            "/_search",
            &json!({ "pit": { "id": pit_id }, "size": 1 }),
        )
        .await;
    assert_eq!(gone.status, 404, "{}", gone.text());
    assert_eq!(gone.error_type(), "search_context_missing_exception");

    // A scroll materializes its page list once; a later write never appears.
    let scroll = lab
        .json(
            "POST",
            "/sc/_search?scroll=1m",
            &json!({ "size": 2, "sort": [{ "n": { "order": "asc" } }] }),
        )
        .await;
    assert_eq!(scroll.status, 200, "{}", scroll.text());
    let scroll_id = scroll.json()["_scroll_id"]
        .as_str()
        .expect("_scroll_id")
        .to_string();
    assert_eq!(total(&scroll), 6);
    assert_eq!(ids(&scroll), vec!["1".to_string(), "2".to_string()]);
    assert_eq!(
        put_doc(&lab, "sc", "7", json!({ "n": 7 })).await.status,
        201
    );
    let page = lab
        .json(
            "POST",
            "/_search/scroll",
            &json!({ "scroll": "1m", "scroll_id": scroll_id.clone() }),
        )
        .await;
    assert_eq!(page.status, 200, "{}", page.text());
    assert_eq!(total(&page), 6, "a scroll keeps the generation it opened");
    assert_eq!(ids(&page), vec!["3".to_string(), "4".to_string()]);
    let cleared = lab
        .json("DELETE", "/_search/scroll", &json!({ "scroll_id": scroll_id }))
        .await;
    assert_eq!(cleared.status, 200, "{}", cleared.text());
    assert_eq!(cleared.json()["num_freed"], 1);
}

#[tokio::test]
async fn os_scroll_context_limit_and_expiry() {
    let lab = OsLab::boot().await;
    assert_eq!(create_plain(&lab, "lim").await.status, 200);
    assert_eq!(
        put_doc(&lab, "lim", "1", json!({ "n": 1 })).await.status,
        201
    );

    // The real dynamic setting bounds the registry.
    let set = lab
        .json(
            "PUT",
            "/_cluster/settings",
            &json!({ "persistent": { "search.max_open_scroll_context": 1 } }),
        )
        .await;
    assert_eq!(set.status, 200, "{}", set.text());

    let first = lab
        .json("POST", "/lim/_search?scroll=1m", &json!({ "size": 1 }))
        .await;
    assert_eq!(first.status, 200, "{}", first.text());
    let first_id = first.json()["_scroll_id"]
        .as_str()
        .expect("_scroll_id")
        .to_string();

    let refused = lab
        .json("POST", "/lim/_search?scroll=1m", &json!({ "size": 1 }))
        .await;
    assert_eq!(refused.status, 429, "{}", refused.text());
    assert_eq!(refused.error_type(), "too_many_scroll_contexts");
    assert!(
        refused.error_reason().contains('1'),
        "{}",
        refused.text()
    );

    // Releasing the first context makes room again.
    let cleared = lab
        .json(
            "DELETE",
            "/_search/scroll",
            &json!({ "scroll_id": first_id }),
        )
        .await;
    assert_eq!(cleared.status, 200, "{}", cleared.text());
    assert_eq!(cleared.json()["num_freed"], 1);
    let reopened = lab
        .json("POST", "/lim/_search?scroll=1m", &json!({ "size": 1 }))
        .await;
    assert_eq!(reopened.status, 200, "{}", reopened.text());
    let reopened_id = reopened.json()["_scroll_id"]
        .as_str()
        .expect("_scroll_id")
        .to_string();

    // Lift the bound to two so a short-lived context can coexist with it.
    let raise = lab
        .json(
            "PUT",
            "/_cluster/settings",
            &json!({ "persistent": { "search.max_open_scroll_context": 2 } }),
        )
        .await;
    assert_eq!(raise.status, 200, "{}", raise.text());

    // A context whose `keep_alive` has passed is purged on the next operation.
    let short = lab
        .json("POST", "/lim/_search?scroll=1ms", &json!({ "size": 1 }))
        .await;
    assert_eq!(short.status, 200, "{}", short.text());
    let short_id = short.json()["_scroll_id"]
        .as_str()
        .expect("_scroll_id")
        .to_string();
    tokio::time::sleep(std::time::Duration::from_millis(30)).await;
    let expired = lab
        .json(
            "POST",
            "/_search/scroll",
            &json!({ "scroll": "1ms", "scroll_id": short_id }),
        )
        .await;
    assert_eq!(expired.status, 404, "{}", expired.text());
    assert_eq!(expired.error_type(), "search_context_missing_exception");

    // The long-lived context is still there after the purge.
    let live = lab
        .json(
            "POST",
            "/_search/scroll",
            &json!({ "scroll": "1m", "scroll_id": reopened_id.clone() }),
        )
        .await;
    assert_eq!(live.status, 200, "{}", live.text());
    let cleared = lab
        .json(
            "DELETE",
            "/_search/scroll",
            &json!({ "scroll_id": reopened_id }),
        )
        .await;
    assert_eq!(cleared.status, 200, "{}", cleared.text());
}

// ---------------------------------------------------------------------------
// T244 — `_validate/query` and `_search_shards` are real; the template and
// rank-eval surfaces are named refusals that cite their own matrix rows
// ---------------------------------------------------------------------------

/// `POST /{index}/_validate/query` parses and lowers the body without running
/// it, and reports exactly the error a real `_search` would raise.
#[tokio::test]
async fn os_validate_query_agrees_with_execution() {
    let lab = OsLab::boot().await;
    assert_eq!(
        create(&lab, "val", json!({ "title": { "type": "text" } }))
            .await
            .status,
        200
    );

    let valid = lab
        .json(
            "POST",
            "/val/_validate/query",
            &json!({ "query": { "match": { "title": "hello" } } }),
        )
        .await;
    assert_eq!(valid.status, 200, "{}", valid.text());
    assert_eq!(valid.json()["valid"], true, "{}", valid.text());
    assert_eq!(
        valid.json()["explanations"][0]["index"],
        "val",
        "{}",
        valid.text()
    );

    // A body the executor refuses is `valid: false` with the same reason.
    let body = json!({ "query": { "not_a_query": { "title": "hello" } } });
    let invalid = lab.json("POST", "/val/_validate/query", &body).await;
    assert_eq!(invalid.status, 200, "{}", invalid.text());
    assert_eq!(invalid.json()["valid"], false, "{}", invalid.text());
    let explanation = invalid.json()["explanations"][0]["explanation"]
        .as_str()
        .expect("explanation")
        .to_string();
    assert!(
        explanation.contains("not_a_query"),
        "{}",
        invalid.text()
    );

    // Executing the same body fails with the same message, so the two agree.
    let executed = search(&lab, "val", body.clone()).await;
    assert_eq!(executed.status, 400, "{}", executed.text());
    assert!(
        explanation.ends_with(&executed.error_reason()),
        "the validate explanation [{explanation}] does not end with the execution reason [{}]",
        executed.error_reason()
    );
}

/// `GET /{index}/_search_shards` returns the real shard table: one `STARTED`
/// primary per shard and one `UNASSIGNED` copy per configured replica, which is
/// the same unassigned count `_cluster/health` reports.
#[tokio::test]
async fn os_search_shards_real_set() {
    let lab = OsLab::boot().await;
    // This build serves exactly one primary shard per index, so the real set is
    // one started primary plus one unassigned copy per configured replica.
    let created = create_with_settings(
        &lab,
        "sharded",
        json!({ "title": { "type": "text" } }),
        json!({ "number_of_shards": 1, "number_of_replicas": 2 }),
    )
    .await;
    assert_eq!(created.status, 200, "{}", created.text());

    let reply = lab.request("GET", "/sharded/_search_shards").await;
    assert_eq!(reply.status, 200, "{}", reply.text());
    let node = lab.engine.node_id();
    assert_eq!(
        reply.json()["nodes"][node]["name"], node,
        "{}",
        reply.text()
    );
    assert_eq!(reply.json()["indices"]["sharded"], json!({}));
    let shards = reply.json()["shards"].as_array().expect("shards").clone();
    assert_eq!(shards.len(), 1, "{}", reply.text());
    let mut primaries = 0;
    let mut replicas = 0;
    for copies in &shards {
        let copies = copies.as_array().expect("copies");
        assert_eq!(copies.len(), 3, "one primary and two replicas: {copies:?}");
        for copy in copies {
            if copy["primary"] == true {
                primaries += 1;
                assert_eq!(copy["state"], "STARTED");
                assert_eq!(copy["node"], node);
            } else {
                replicas += 1;
                assert_eq!(copy["state"], "UNASSIGNED");
                assert_eq!(copy["node"], Value::Null);
            }
        }
    }
    assert_eq!((primaries, replicas), (1, 2));

    let health = lab.request("GET", "/_cluster/health/sharded").await;
    assert_eq!(health.json()["unassigned_shards"], replicas);
    assert_eq!(health.json()["active_primary_shards"], primaries);
    assert_eq!(health.json()["active_shards"], primaries);
}

async fn assert_route_refusal(lab: &OsLab, method: &str, path: &str, row: &str) {
    let reply = lab.request(method, path).await;
    assert_eq!(reply.status, 400, "{path}: {}", reply.text());
    assert!(
        reply.error_reason().contains(row),
        "{path} must cite {row}: {}",
        reply.text()
    );
}

/// `_search/template`, `_render/template` and `_search_template` are their own
/// surface (`OS-D6-057`), never the implemented `_msearch` row.
#[tokio::test]
async fn os_probe_search_templates() {
    let lab = OsLab::boot().await;
    assert_eq!(create_plain(&lab, "tmpl").await.status, 200);
    for path in ["/_search/template", "/_render/template", "/_search_template"] {
        assert_route_refusal(&lab, "POST", path, "OS-D6-057").await;
    }
    // `_search` itself is served, so the template refusal is not a catch-all.
    let search_ok = search(&lab, "tmpl", json!({ "query": { "match_all": {} } })).await;
    assert_eq!(search_ok.status, 200, "{}", search_ok.text());
}

/// `_rank_eval` is refused by name with its own row.
#[tokio::test]
async fn os_probe_rank_eval() {
    let lab = OsLab::boot().await;
    assert_eq!(create_plain(&lab, "rank").await.status, 200);
    assert_route_refusal(&lab, "POST", "/_rank_eval", "OS-D6-058").await;
}

/// `_search/point_in_time` is refused by name (`OS-D6-059`); the served PIT
/// form is `_pit`.
#[tokio::test]
async fn os_probe_search_point_in_time_path() {
    let lab = OsLab::boot().await;
    assert_eq!(create_plain(&lab, "pitpath").await.status, 200);
    assert_route_refusal(&lab, "POST", "/_search/point_in_time", "OS-D6-059").await;
    // `_search` still routes to the real executor.
    let search_ok = search(&lab, "pitpath", json!({ "query": { "match_all": {} } })).await;
    assert_eq!(search_ok.status, 200, "{}", search_ok.text());
}
