#![cfg(feature = "complete-product")]
//! Filtered search by payload conformance (US2) — 020 T045–T047/T056; FR-060–FR-065.
//!
//! One payload index per kind, structured payloads, and every filter operator
//! compared to an **explicitly written** expected id set (the in-memory boolean
//! ground truth). A filter over an unindexed field must still be correct and
//! report `index_used=false` (FR-064).

mod support;

use std::collections::BTreeSet;

use serde_json::json;
use spacestorage_vector::filter::{Filter, FilterLeaf};
use spacestorage_vector::model::named_vector::IndexKind;
use spacestorage_vector::payload_index::PayloadIndexKind;
use spacestorage_vector::SearchResult;
use support::vector_live::{EngineLab, FixturePoint};

/// One fixture point per payload shape; ids are `p0..p9`.
fn fixture() -> Vec<FixturePoint> {
    let rows: Vec<(&str, serde_json::Value)> = vec![
        (
            "p0",
            json!({"genre":"a","n":0,"x":0.0,"flag":true,"uid":"u0","opt":null,
                "created":"2021-01-01T00:00:00Z","tag":"red","text":"quick brown",
                "loc":{"lon":0.0,"lat":0.0},"dims":[{"k":"size","v":1},{"k":"color","v":2}]}),
        ),
        (
            "p1",
            json!({"genre":"a","n":1,"x":1.5,"flag":false,"uid":"u1","opt":null,
                "created":"2021-01-02T00:00:00Z","tag":"red","text":"quick red",
                "loc":{"lon":1.0,"lat":0.0},"dims":[{"k":"size","v":5}]}),
        ),
        (
            "p2",
            json!({"genre":"b","n":2,"x":3.0,"flag":true,"uid":"u2","opt":"x",
                "created":"2021-01-03T00:00:00Z","tag":"blue","text":"brown fox",
                "loc":{"lon":2.0,"lat":0.0},"dims":[{"k":"size","v":1},{"k":"other","v":9}]}),
        ),
        (
            "p3",
            json!({"genre":"b","n":3,"x":4.5,"flag":false,"uid":"u3","opt":"x",
                "created":"2021-01-04T00:00:00Z","tag":"blue","text":"quick fox",
                "loc":{"lon":3.0,"lat":0.0},"dims":[{"k":"size","v":9}]}),
        ),
        (
            "p4",
            json!({"genre":"a","n":4,"x":6.0,"flag":true,"uid":"u4","opt":null,
                "created":"2021-01-05T00:00:00Z","tag":"red","text":"lazy dog",
                "loc":{"lon":4.0,"lat":0.0}}),
        ),
        (
            "p5",
            json!({"genre":"b","n":5,"x":7.5,"flag":false,"uid":"u5","opt":"y",
                "created":"2021-01-06T00:00:00Z","tag":"blue","text":"quick brown fox",
                "loc":{"lon":5.0,"lat":0.0}}),
        ),
        (
            "p6",
            json!({"genre":"a","n":6,"x":9.0,"flag":true,"uid":"u6","opt":"y",
                "created":"2021-01-07T00:00:00Z","tag":"red","text":"brown dog",
                "loc":{"lon":6.0,"lat":0.0}}),
        ),
        (
            "p7",
            json!({"genre":"b","n":7,"x":10.5,"flag":false,"uid":"u7","opt":null,
                "created":"2021-01-08T00:00:00Z","tag":"blue","text":"fox",
                "loc":{"lon":7.0,"lat":0.0}}),
        ),
        (
            "p8",
            json!({"genre":"a","n":8,"x":12.0,"flag":true,"uid":"u8","opt":"z",
                "created":"2021-01-09T00:00:00Z","tag":"red","text":"dog",
                "loc":{"lon":8.0,"lat":0.0}}),
        ),
        (
            "p9",
            json!({"genre":"b","n":9,"x":13.5,"flag":false,"uid":"u9","opt":null,
                "created":"2021-01-10T00:00:00Z","tag":"blue","text":"",
                "loc":{"lon":9.0,"lat":0.0}}),
        ),
    ];
    rows.into_iter()
        .map(|(id, payload)| {
            FixturePoint::new(id, vec![1.0, id[1..].parse::<f32>().unwrap()]).with_payload(payload)
        })
        .collect()
}

/// Build a lab with one payload index per kind over the shared fixture.
async fn indexed_lab() -> (EngineLab, Vec<FixturePoint>) {
    let lab = EngineLab::boot().await;
    lab.create_dense("embeddings", "dense", 2, "cosine", "float32", IndexKind::Plain)
        .await;
    let fixture = fixture();
    lab.upsert("embeddings", "dense", &fixture).await;
    for (field, kind) in [
        ("genre", PayloadIndexKind::Keyword),
        ("n", PayloadIndexKind::Integer),
        ("x", PayloadIndexKind::Float),
        ("flag", PayloadIndexKind::Bool),
        ("uid", PayloadIndexKind::Uuid),
        ("opt", PayloadIndexKind::Null),
        ("created", PayloadIndexKind::Datetime),
        ("loc", PayloadIndexKind::Geo),
        ("text", PayloadIndexKind::FulltextBm25),
        ("tag", PayloadIndexKind::Facet),
    ] {
        lab.create_payload_index("embeddings", field, kind).await;
    }
    (lab, fixture)
}

fn id_set(res: &SearchResult) -> BTreeSet<String> {
    res.results.iter().map(|r| r.id.clone()).collect()
}

fn expected(ids: &[&str]) -> BTreeSet<String> {
    ids.iter().map(|s| s.to_string()).collect()
}

async fn filtered(lab: &EngineLab, filter: Filter) -> SearchResult {
    lab.search_filtered("embeddings", "dense", &[1.0, 1.0], 100, filter)
        .await
}

/// T045 (US2.1/2/3; SC-002): one payload index per kind; `must: match(value)`,
/// `range`, and the three geo predicates each equal the Boolean ground truth.
#[tokio::test]
async fn every_payload_index_kind_filters_to_the_ground_truth() {
    let (lab, _fixture) = indexed_lab().await;

    // keyword match(value)
    let res = filtered(&lab, Filter::leaf(FilterLeaf::match_value("genre", "a"))).await;
    assert_eq!(id_set(&res), expected(&["p0", "p1", "p4", "p6", "p8"]));
    assert!(res.index_used, "keyword field has an index");

    // integer range gt
    let res = filtered(
        &lab,
        Filter::leaf(FilterLeaf::range("n", Some(json!(6)), None, None, None)),
    )
    .await;
    assert_eq!(id_set(&res), expected(&["p7", "p8", "p9"]));

    // integer range gte + lt
    let res = filtered(
        &lab,
        Filter::leaf(FilterLeaf::range("n", None, Some(json!(2)), Some(json!(5)), None)),
    )
    .await;
    assert_eq!(id_set(&res), expected(&["p2", "p3", "p4"]));

    // float range lte
    let res = filtered(
        &lab,
        Filter::leaf(FilterLeaf::range("x", None, None, None, Some(json!(3.0)))),
    )
    .await;
    assert_eq!(id_set(&res), expected(&["p0", "p1", "p2"]));

    // datetime range gte (ISO-8601 string)
    let res = filtered(
        &lab,
        Filter::leaf(FilterLeaf::range(
            "created",
            None,
            Some(json!("2021-01-05T00:00:00Z")),
            None,
            None,
        )),
    )
    .await;
    assert_eq!(id_set(&res), expected(&["p4", "p5", "p6", "p7", "p8", "p9"]));

    // bool match
    let res = filtered(&lab, Filter::leaf(FilterLeaf::match_value("flag", true))).await;
    assert_eq!(id_set(&res), expected(&["p0", "p2", "p4", "p6", "p8"]));

    // uuid match
    let res = filtered(&lab, Filter::leaf(FilterLeaf::match_value("uid", "u7"))).await;
    assert_eq!(id_set(&res), expected(&["p7"]));

    // facet match(value)
    let res = filtered(&lab, Filter::leaf(FilterLeaf::match_value("tag", "red"))).await;
    assert_eq!(id_set(&res), expected(&["p0", "p1", "p4", "p6", "p8"]));

    // geo bounding box: lon in [-1, 1.5], lat in [-1, 1]
    let res = filtered(
        &lab,
        Filter::leaf(FilterLeaf::geo_bounding_box("loc", [-1.0, 1.0], [1.5, -1.0])),
    )
    .await;
    assert_eq!(id_set(&res), expected(&["p0", "p1"]));

    // geo radius: 250 km around (0, 0) → lon 0..~2.25 deg
    let res = filtered(
        &lab,
        Filter::leaf(FilterLeaf::geo_radius("loc", [0.0, 0.0], 250_000.0)),
    )
    .await;
    assert_eq!(id_set(&res), expected(&["p0", "p1", "p2"]));

    // geo polygon: square lon [-0.5, 2.5], lat [-1, 1] (points strictly inside)
    let res = filtered(
        &lab,
        Filter::leaf(FilterLeaf::geo_polygon(
            "loc",
            vec![[-0.5, -1.0], [2.5, -1.0], [2.5, 1.0], [-0.5, 1.0]],
            vec![],
        )),
    )
    .await;
    assert_eq!(id_set(&res), expected(&["p0", "p1", "p2"]));
}

/// T046 (US2.4/5/6; FR-063): `must_not` + `should` + `min_should`, `nested`
/// within one object, and the id/vector/emptiness/count/slice leaves.
#[tokio::test]
async fn boolean_composition_nested_and_scalar_leaves_match_ground_truth() {
    let (lab, _fixture) = indexed_lab().await;

    // must_not
    let res = filtered(
        &lab,
        Filter::new().must_not(Filter::leaf(FilterLeaf::match_value("genre", "a"))),
    )
    .await;
    assert_eq!(id_set(&res), expected(&["p2", "p3", "p5", "p7", "p9"]));

    // should (OR), default min_should = 1
    let res = filtered(
        &lab,
        Filter::new()
            .should(Filter::leaf(FilterLeaf::match_value("genre", "a")))
            .should(Filter::leaf(FilterLeaf::match_value("flag", true))),
    )
    .await;
    assert_eq!(
        id_set(&res),
        expected(&["p0", "p1", "p2", "p4", "p6", "p8"]),
    );

    // min_should = 2 over three clauses
    let res = filtered(
        &lab,
        Filter::new()
            .should(Filter::leaf(FilterLeaf::match_value("genre", "a")))
            .should(Filter::leaf(FilterLeaf::match_value("flag", true)))
            .should(Filter::leaf(FilterLeaf::match_value("tag", "red")))
            .with_min_should(2),
    )
    .await;
    assert_eq!(id_set(&res), expected(&["p0", "p1", "p4", "p6", "p8"]));

    // must + must_not
    let res = filtered(
        &lab,
        Filter::new()
            .must(Filter::leaf(FilterLeaf::match_value("genre", "b")))
            .must_not(Filter::leaf(FilterLeaf::match_value("flag", true))),
    )
    .await;
    assert_eq!(id_set(&res), expected(&["p3", "p5", "p7", "p9"]));

    // nested: k=size AND v>=9 within a *single* object (p3 has it; p2 does not,
    // because p2 splits k=size and v=9 across two objects — FR-063).
    let res = filtered(
        &lab,
        Filter::leaf(FilterLeaf::nested(
            "dims",
            Filter::new()
                .must(Filter::leaf(FilterLeaf::match_value("k", "size")))
                .must(Filter::leaf(FilterLeaf::range("v", None, Some(json!(9)), None, None))),
        )),
    )
    .await;
    assert_eq!(id_set(&res), expected(&["p3"]), "nested must not match across objects");

    // has_id
    let res = filtered(
        &lab,
        Filter::leaf(FilterLeaf::has_id(vec!["p2".into(), "p5".into()])),
    )
    .await;
    assert_eq!(id_set(&res), expected(&["p2", "p5"]));

    // has_vector (all points carry "dense")
    let res = filtered(&lab, Filter::leaf(FilterLeaf::has_vector("dense"))).await;
    assert_eq!(id_set(&res).len(), 10);
    let res = filtered(&lab, Filter::leaf(FilterLeaf::has_vector("missing"))).await;
    assert!(id_set(&res).is_empty());

    // is_null / is_empty on "opt"
    let res = filtered(&lab, Filter::leaf(FilterLeaf::is_null("opt"))).await;
    assert_eq!(id_set(&res), expected(&["p0", "p1", "p4", "p7", "p9"]));
    let res = filtered(&lab, Filter::leaf(FilterLeaf::is_empty("missing"))).await;
    assert_eq!(id_set(&res).len(), 10);

    // values_count on the "dims" array
    let res = filtered(
        &lab,
        Filter::leaf(FilterLeaf::values_count("dims", None, Some(2), None, None)),
    )
    .await;
    assert_eq!(id_set(&res), expected(&["p0", "p2"]));
    let res = filtered(
        &lab,
        Filter::leaf(FilterLeaf::values_count("dims", None, Some(1), None, None)),
    )
    .await;
    assert_eq!(id_set(&res), expected(&["p0", "p1", "p2", "p3"]));

    // full-text: all query tokens must be present
    let res = filtered(&lab, Filter::leaf(FilterLeaf::match_text("text", "quick brown"))).await;
    assert_eq!(id_set(&res), expected(&["p0", "p5"]));
    let res = filtered(&lab, Filter::leaf(FilterLeaf::match_text("text", "brown"))).await;
    assert_eq!(id_set(&res), expected(&["p0", "p2", "p5", "p6"]));
    let res = filtered(&lab, Filter::leaf(FilterLeaf::match_text_any("text", "lazy dog"))).await;
    assert_eq!(id_set(&res), expected(&["p4", "p6", "p8"]));

    // slice over the matched set (ordered by id)
    let res = filtered(
        &lab,
        Filter::new()
            .must(Filter::leaf(FilterLeaf::match_value("genre", "a")))
            .must(Filter::leaf(FilterLeaf::slice(1, 2))),
    )
    .await;
    assert_eq!(id_set(&res), expected(&["p1", "p4"]));
}

/// T047 (US2.7; FR-064): an unindexed field is still correct via fallback and
/// reports `index_used=false`; the forward-only index leaves earlier writes
/// correct when the index is created after them.
#[tokio::test]
async fn unindexed_fallback_reports_index_not_used_and_forward_only_is_correct() {
    let lab = EngineLab::boot().await;
    lab.create_dense("embeddings", "dense", 2, "cosine", "float32", IndexKind::Plain)
        .await;
    let fixture = fixture();

    // Write the first half *before* any index exists.
    lab.upsert("embeddings", "dense", &fixture[..5]).await;
    // Forward-only: create the index now; earlier writes are not backfilled.
    lab.create_payload_index("embeddings", "genre", PayloadIndexKind::Keyword).await;
    // Write the second half *after* the index exists.
    lab.upsert("embeddings", "dense", &fixture[5..]).await;

    // The indexed field returns every `genre=a` point, including the pre-index writes.
    let res = filtered(&lab, Filter::leaf(FilterLeaf::match_value("genre", "a"))).await;
    assert_eq!(id_set(&res), expected(&["p0", "p1", "p4", "p6", "p8"]));
    assert!(res.index_used, "genre is indexed");

    // A field with no index is still correct and reports index_used=false.
    let res = filtered(
        &lab,
        Filter::leaf(FilterLeaf::range("n", Some(json!(6)), None, None, None)),
    )
    .await;
    assert_eq!(id_set(&res), expected(&["p7", "p8", "p9"]));
    assert!(!res.index_used, "no payload index on `n` → index_used=false");

    // The canonical result surfaces the flag too (FR-064).
    let mut req = spacestorage_vector::SearchRequest::nearest("dense", vec![1.0, 1.0], 100);
    req.filter = Some(Filter::leaf(FilterLeaf::range(
        "n",
        Some(json!(6)),
        None,
        None,
        None,
    )));
    let canonical = lab
        .engine
        .search_canonical("vector", "embeddings", req)
        .await
        .unwrap();
    assert_eq!(canonical["$d"]["index_used"], false);
}

/// T056 (FR-044/FR-065): the `filtered_knn` op is dispatched with a filter and
/// reports the filter strategy; `update payload` reflects the new value through
/// the index (and advances the version).
#[tokio::test]
async fn filtered_knn_dispatch_reports_strategy_and_update_payload_reflects() {
    use spacestorage_query::capability::VectorCapability;

    let (lab, _fixture) = indexed_lab().await;

    // Direct engine path reports a strategy and matches the ground truth.
    let res = filtered(&lab, Filter::leaf(FilterLeaf::match_value("genre", "a"))).await;
    assert!(matches!(
        res.filter_strategy.as_str(),
        "exact" | "push_down" | "post_filter"
    ));
    assert_eq!(id_set(&res), expected(&["p0", "p1", "p4", "p6", "p8"]));

    // The `003` dispatch seam accepts a canonical filter object.
    let args = json!({
        "vector_name": "dense",
        "query": [1.0, 1.0],
        "limit": 100,
        "filter": {"match": {"mode": "value", "field": "genre", "value": "a"}},
    });
    let out = lab
        .engine
        .dispatch("vector", "embeddings", "vector_collection", "filtered_knn", &args.to_string())
        .unwrap();
    assert_eq!(out.tag, "vector_search/result");
    let ids: BTreeSet<String> = out
        .rows
        .iter()
        .filter_map(|row| row[0].clone())
        .collect();
    assert_eq!(ids, expected(&["p0", "p1", "p4", "p6", "p8"]));
    let envelope: serde_json::Value = serde_json::from_slice(out.blob.as_ref().unwrap()).unwrap();
    assert_eq!(envelope["$d"]["index_used"], true);

    // `update payload` rewrites the indexed field and the filter sees the change.
    let version = lab
        .engine
        .update_payload(
            "vector",
            "embeddings",
            "p2",
            spacestorage_vector::model::payload::PayloadOp::set(json!({"genre": "a"})),
        )
        .unwrap();
    assert!(version >= 1);
    let res = filtered(&lab, Filter::leaf(FilterLeaf::match_value("genre", "a"))).await;
    assert!(id_set(&res).contains("p2"), "updated payload is filtered");

    // `clear` removes the payload and the filter no longer matches the point.
    lab.engine
        .update_payload(
            "vector",
            "embeddings",
            "p0",
            spacestorage_vector::model::payload::PayloadOp::clear(),
        )
        .unwrap();
    let res = filtered(&lab, Filter::leaf(FilterLeaf::match_value("genre", "a"))).await;
    assert!(!id_set(&res).contains("p0"), "cleared payload no longer matches");
}
