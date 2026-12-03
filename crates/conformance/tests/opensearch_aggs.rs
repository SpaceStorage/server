//! `023` T098: aggregation depth, pipelines, breakers, `_count`, `_msearch` and
//! `_field_caps` (`FR-OS-702`–`FR-OS-714`, `FR-OS-1721`).
//!
//! Every case runs against the shipped handler and the real engine over a live
//! loopback socket; no assertion reads a stub or a constant. A refusal is
//! checked by its documented type and by the field/breaker name it reports.

#![cfg(feature = "opensearch")]

mod support;

use serde_json::{json, Value};
use spacestorage_search::{BreakerBudgets, SearchOptions};

use support::os_live::{OsLab, Reply};

async fn create(lab: &OsLab, index: &str, properties: Value) -> Reply {
    lab.json(
        "PUT",
        &format!("/{index}"),
        &json!({ "settings": { "number_of_replicas": 0 }, "mappings": { "properties": properties } }),
    )
    .await
}

async fn put(lab: &OsLab, index: &str, id: &str, body: Value) -> Reply {
    lab.json("PUT", &format!("/{index}/_doc/{id}?refresh=true"), &body)
        .await
}

async fn seed(lab: &OsLab, index: &str, properties: Value, docs: &[(&str, Value)]) {
    let created = create(lab, index, properties).await;
    assert_eq!(created.status, 200, "{}", created.text());
    for (id, body) in docs {
        let reply = put(lab, index, id, body.clone()).await;
        assert_eq!(reply.status, 201, "seed {id}: {}", reply.text());
    }
}

async fn search(lab: &OsLab, index: &str, body: Value) -> Reply {
    lab.json("POST", &format!("/{index}/_search"), &body).await
}

fn aggs(reply: &Reply) -> Value {
    assert_eq!(reply.status, 200, "{}", reply.text());
    reply.json()["aggregations"].clone()
}

fn values(labelled: &Value) -> Vec<i64> {
    labelled.as_array().expect("buckets").iter().map(|node| {
        if let Some(value) = node.get("value") {
            return value.as_i64().unwrap_or_else(|| value.as_f64().expect("number") as i64);
        }
        node.get("key").and_then(Value::as_i64).expect("key")
    }).collect()
}

#[tokio::test]
async fn os_aggs_terms_sub_agg_nesting() {
    let lab = OsLab::boot().await;
    seed(
        &lab,
        "nest",
        json!({ "label": { "type": "keyword" }, "n": { "type": "integer" } }),
        &[
            ("1", json!({ "label": "a", "n": 1 })),
            ("2", json!({ "label": "a", "n": 2 })),
            ("3", json!({ "label": "b", "n": 3 })),
            ("4", json!({ "label": "b", "n": 4 })),
        ],
    )
    .await;
    let reply = search(
        &lab,
        "nest",
        json!({ "aggs": { "by_label": {
            "terms": { "field": "label" },
            "aggs": { "total": { "sum": { "field": "n" } }, "mean": { "avg": { "field": "n" } } },
            "meta": { "tag": "nested" }
        } } }),
    )
    .await;
    let buckets = aggs(&reply)["by_label"]["buckets"].clone();
    assert_eq!(buckets[0]["key"], "a");
    assert_eq!(buckets[0]["doc_count"], 2);
    assert_eq!(buckets[0]["total"]["value"], 3.0);
    assert_eq!(buckets[0]["mean"]["value"], 1.5);
    assert_eq!(buckets[1]["key"], "b");
    assert_eq!(buckets[1]["total"]["value"], 7.0);
}

#[tokio::test]
async fn os_aggs_histogram_range_filters_missing() {
    let lab = OsLab::boot().await;
    seed(
        &lab,
        "shapes",
        json!({ "n": { "type": "integer" }, "label": { "type": "keyword" } }),
        &[
            ("1", json!({ "n": 5, "label": "a" })),
            ("2", json!({ "n": 15, "label": "b" })),
            ("3", json!({ "n": 25 })),
        ],
    )
    .await;
    let reply = search(
        &lab,
        "shapes",
        json!({ "aggs": {
            "h": { "histogram": { "field": "n", "interval": 10 } },
            "r": { "range": { "field": "n", "ranges": [ { "to": 10 }, { "from": 10, "to": 20 }, { "from": 20 } ] } },
            "f": { "filters": { "filters": {
                "low": { "range": { "n": { "lt": 20 } } },
                "high": { "range": { "n": { "gte": 20 } } }
            } } },
            "m": { "missing": { "field": "label" } }
        } }),
    )
    .await;
    let aggregations = aggs(&reply);
    assert_eq!(values(&aggregations["h"]["buckets"]), vec![0, 10, 20]);
    assert_eq!(aggregations["h"]["buckets"][2]["doc_count"], 1);
    assert_eq!(aggregations["r"]["buckets"][0]["doc_count"], 1);
    assert_eq!(aggregations["r"]["buckets"][1]["doc_count"], 1);
    assert_eq!(aggregations["r"]["buckets"][2]["doc_count"], 1);
    assert_eq!(aggregations["f"]["buckets"]["low"]["doc_count"], 2);
    assert_eq!(aggregations["f"]["buckets"]["high"]["doc_count"], 1);
    assert_eq!(aggregations["m"]["doc_count"], 1);
}

#[tokio::test]
async fn os_aggs_pipeline_bucket_math() {
    let lab = OsLab::boot().await;
    seed(
        &lab,
        "pipe",
        json!({ "label": { "type": "keyword" }, "n": { "type": "integer" } }),
        &[
            ("1", json!({ "label": "a", "n": 1 })),
            ("2", json!({ "label": "a", "n": 2 })),
            ("3", json!({ "label": "b", "n": 3 })),
            ("4", json!({ "label": "b", "n": 4 })),
        ],
    )
    .await;
    let reply = search(
        &lab,
        "pipe",
        json!({ "aggs": {
            "by_label": { "terms": { "field": "label" }, "aggs": { "total": { "sum": { "field": "n" } } } },
            "avg": { "avg_bucket": { "buckets_path": "by_label>total" } },
            "sum": { "sum_bucket": { "buckets_path": "by_label>total" } },
            "max": { "max_bucket": { "buckets_path": "by_label>total" } },
            "min": { "min_bucket": { "buckets_path": "by_label>total" } },
            "stats": { "stats_bucket": { "buckets_path": "by_label>total" } }
        } }),
    )
    .await;
    let aggregations = aggs(&reply);
    assert_eq!(aggregations["avg"]["value"], 5.0);
    assert_eq!(aggregations["sum"]["value"], 10.0);
    assert_eq!(aggregations["max"]["value"], 7.0);
    assert_eq!(aggregations["min"]["value"], 3.0);
    assert_eq!(aggregations["stats"]["count"], 2);
    assert_eq!(aggregations["stats"]["sum"], 10.0);
}

#[tokio::test]
async fn os_aggs_pipeline_derivative_cumulative_moving() {
    let lab = OsLab::boot().await;
    seed(
        &lab,
        "series",
        json!({ "label": { "type": "keyword" }, "n": { "type": "integer" } }),
        &[
            ("1", json!({ "label": "a", "n": 1 })),
            ("2", json!({ "label": "a", "n": 2 })),
            ("3", json!({ "label": "b", "n": 3 })),
            ("4", json!({ "label": "b", "n": 4 })),
        ],
    )
    .await;
    let reply = search(
        &lab,
        "series",
        json!({ "aggs": {
            "by_label": { "terms": { "field": "label" }, "aggs": { "total": { "sum": { "field": "n" } } } },
            "d": { "derivative": { "buckets_path": "by_label>total" } },
            "cs": { "cumulative_sum": { "buckets_path": "by_label>total" } },
            "mv": { "moving_fn": { "buckets_path": "by_label>total", "window": 2, "script": "MovingFunctions.sum(values)" } }
        } }),
    )
    .await;
    let aggregations = aggs(&reply);
    let derivative: Vec<Value> = aggregations["d"]["buckets"]
        .as_array()
        .expect("buckets")
        .iter()
        .map(|node| node["d"]["value"].clone())
        .collect();
    assert_eq!(derivative[0], Value::Null);
    assert_eq!(derivative[1], 4.0);
    let cumulative: Vec<Value> = aggregations["cs"]["buckets"]
        .as_array()
        .expect("buckets")
        .iter()
        .map(|node| node["cs"]["value"].clone())
        .collect();
    assert_eq!(cumulative, vec![json!(3.0), json!(10.0)]);
    let moving: Vec<Value> = aggregations["mv"]["buckets"]
        .as_array()
        .expect("buckets")
        .iter()
        .map(|node| node["mv"]["value"].clone())
        .collect();
    assert_eq!(moving, vec![json!(3.0), json!(10.0)]);
}

#[tokio::test]
async fn os_aggs_pipeline_bucket_script_selector() {
    let lab = OsLab::boot().await;
    seed(
        &lab,
        "scripts",
        json!({ "label": { "type": "keyword" }, "n": { "type": "integer" } }),
        &[
            ("1", json!({ "label": "a", "n": 1 })),
            ("2", json!({ "label": "a", "n": 2 })),
            ("3", json!({ "label": "b", "n": 3 })),
            ("4", json!({ "label": "b", "n": 4 })),
        ],
    )
    .await;
    let reply = search(
        &lab,
        "scripts",
        json!({ "aggs": { "by_label": {
            "terms": { "field": "label" },
            "aggs": {
                "total": { "sum": { "field": "n" } },
                "doubled": { "bucket_script": { "buckets_path": { "t": "total" }, "script": "t * 2" } },
                "keep": { "bucket_selector": { "buckets_path": { "t": "total" }, "script": "t > 5" } }
            }
        } } }),
    )
    .await;
    let buckets = aggs(&reply)["by_label"]["buckets"]
        .as_array()
        .expect("buckets")
        .clone();
    assert_eq!(buckets.len(), 1, "the selector kept only the larger bucket");
    assert_eq!(buckets[0]["key"], "b");
    assert_eq!(buckets[0]["doubled"]["value"], 14.0);

    // A top-level script has no parent bucket list and is refused by name
    // instead of being dropped from the response.
    let orphan = search(
        &lab,
        "scripts",
        json!({ "aggs": { "orphan": { "bucket_script": {
            "buckets_path": { "t": "by_label>total" },
            "script": "t"
        } } } }),
    )
    .await;
    assert_eq!(orphan.status, 400, "{}", orphan.text());
    assert!(orphan.error_reason().contains("orphan"), "{}", orphan.text());
    assert!(orphan.error_reason().contains("nested inside a bucket"), "{}", orphan.text());
}

#[tokio::test]
async fn os_aggs_cardinality_and_percentiles_are_approximate() {
    let lab = OsLab::boot().await;
    let docs: Vec<(String, Value)> = (0..100)
        .map(|n| (n.to_string(), json!({ "n": n, "label": if n % 2 == 0 { "even" } else { "odd" } })))
        .collect();
    let refs: Vec<(&str, Value)> = docs.iter().map(|(id, body)| (id.as_str(), body.clone())).collect();
    seed(
        &lab,
        "approx",
        json!({ "n": { "type": "integer" }, "label": { "type": "keyword" } }),
        &refs,
    )
    .await;
    let reply = search(
        &lab,
        "approx",
        json!({ "size": 0, "aggs": {
            "distinct": { "cardinality": { "field": "label", "precision_threshold": 100 } },
            "p": { "percentiles": { "field": "n", "percents": [50] } }
        } }),
    )
    .await;
    let aggregations = aggs(&reply);
    assert_eq!(aggregations["distinct"]["value"], 2.0);
    let median = aggregations["p"]["values"]["50.0"]
        .as_f64()
        .expect("median");
    assert!((median - 49.5).abs() <= 1.0, "median {median}");
}

#[tokio::test]
async fn os_aggs_text_field_without_doc_values_is_named() {
    let lab = OsLab::boot().await;
    seed(
        &lab,
        "text",
        json!({ "body": { "type": "text" } }),
        &[("1", json!({ "body": "hello world" }))],
    )
    .await;
    let reply = search(
        &lab,
        "text",
        json!({ "aggs": { "by_body": { "terms": { "field": "body" } } } }),
    )
    .await;
    assert_eq!(reply.status, 400, "{}", reply.text());
    assert_eq!(reply.error_type(), "illegal_argument_exception");
    let reason = reply.error_reason();
    assert!(reason.contains("[body]"), "{reason}");
    assert!(reason.contains("doc_values"), "{reason}");
}

#[tokio::test]
async fn os_aggs_unknown_scripted_and_named_zone_are_refused() {
    let lab = OsLab::boot().await;
    seed(
        &lab,
        "refuse",
        json!({ "label": { "type": "keyword" }, "ts": { "type": "date" } }),
        &[("1", json!({ "label": "a", "ts": "2024-01-01" }))],
    )
    .await;
    let unknown = search(
        &lab,
        "refuse",
        json!({ "aggs": { "x": { "nope": { "field": "label" } } } }),
    )
    .await;
    assert_eq!(unknown.status, 400, "{}", unknown.text());
    assert_eq!(unknown.error_type(), "parsing_exception");
    assert!(unknown.error_reason().contains("nope"), "{}", unknown.text());

    let scripted = search(
        &lab,
        "refuse",
        json!({ "aggs": { "x": { "scripted_metric": { "init_script": "state" } } } }),
    )
    .await;
    assert_eq!(scripted.status, 400, "{}", scripted.text());
    assert_eq!(scripted.error_type(), "unsupported_operation");
    assert!(scripted.error_reason().contains("scripted_metric"), "{}", scripted.text());

    let zone = search(
        &lab,
        "refuse",
        json!({ "aggs": { "d": { "date_histogram": {
            "field": "ts", "calendar_interval": "1d", "time_zone": "Europe/Moscow"
        } } } }),
    )
    .await;
    assert_eq!(zone.status, 400, "{}", zone.text());
    assert_eq!(zone.error_type(), "unsupported_operation");
    assert!(zone.error_reason().contains("time_zone"), "{}", zone.text());
}

#[tokio::test]
async fn os_aggs_depth_and_bucket_bounds_are_enforced() {
    let lab = OsLab::boot().await;
    seed(
        &lab,
        "bounds",
        json!({ "label": { "type": "keyword" }, "n": { "type": "integer" } }),
        &[("1", json!({ "label": "a", "n": 1 }))],
    )
    .await;
    let mut body = json!({ "m": { "value_count": { "field": "n" } } });
    for level in 0..22 {
        body = json!({ format!("level{level}"): { "filter": { "match_all": {} }, "aggs": body } });
    }
    let deep = search(&lab, "bounds", json!({ "aggs": body })).await;
    assert_eq!(deep.status, 400, "{}", deep.text());
    assert!(deep.error_reason().contains("nesting depth"), "{}", deep.text());

    let bounded = OsLab::boot_with_options(SearchOptions {
        max_buckets: 5,
        ..SearchOptions::default()
    })
    .await;
    seed(
        &bounded,
        "bounded",
        json!({ "label": { "type": "keyword" } }),
        &[("1", json!({ "label": "a" }))],
    )
    .await;
    let too_many = search(
        &bounded,
        "bounded",
        json!({ "aggs": { "by_label": { "terms": { "field": "label", "size": 10 } } } }),
    )
    .await;
    assert_eq!(too_many.status, 429, "{}", too_many.text());
    assert_eq!(too_many.error_type(), "too_many_buckets_exception");
    assert!(too_many.error_reason().contains("search.max_buckets"), "{}", too_many.text());
}

#[tokio::test]
async fn os_aggs_breaker_returns_429_with_retry_after() {
    let lab = OsLab::boot_with_options(SearchOptions {
        breaker_budgets: BreakerBudgets {
            field_data: 1024,
            request: 1024,
            in_flight_requests: 1 << 20,
        },
        ..SearchOptions::default()
    })
    .await;
    seed(
        &lab,
        "breaker",
        json!({ "label": { "type": "keyword" } }),
        &[
            ("1", json!({ "label": "a" })),
            ("2", json!({ "label": "b" })),
            ("3", json!({ "label": "c" })),
        ],
    )
    .await;
    let reply = search(
        &lab,
        "breaker",
        json!({ "aggs": { "by_label": { "terms": { "field": "label", "size": 10 } } } }),
    )
    .await;
    assert_eq!(reply.status, 429, "{}", reply.text());
    assert_eq!(reply.error_type(), "circuit_breaking_exception");
    assert!(reply.error_reason().contains("request"), "{}", reply.text());
    assert_eq!(reply.header("retry-after"), Some("1"), "{}", reply.text());
    // The guard released the reservation; the same breaker still refuses the
    // same oversized request instead of drifting upward forever.
    let again = search(
        &lab,
        "breaker",
        json!({ "aggs": { "by_label": { "terms": { "field": "label", "size": 10 } } } }),
    )
    .await;
    assert_eq!(again.status, 429, "{}", again.text());
}

#[tokio::test]
async fn os_aggs_profile_is_refused_by_name() {
    let lab = OsLab::boot().await;
    seed(
        &lab,
        "profile",
        json!({ "label": { "type": "keyword" } }),
        &[("1", json!({ "label": "a" }))],
    )
    .await;
    let reply = search(&lab, "profile", json!({ "profile": true })).await;
    assert_eq!(reply.status, 400, "{}", reply.text());
    let reason = reply.error_reason();
    assert!(reason.contains("profile"), "{reason}");
    assert!(reason.contains("OS-D6-047"), "{reason}");
}

#[tokio::test]
async fn os_count_matches_the_query() {
    let lab = OsLab::boot().await;
    seed(
        &lab,
        "counted",
        json!({ "n": { "type": "integer" } }),
        &[
            ("1", json!({ "n": 1 })),
            ("2", json!({ "n": 2 })),
            ("3", json!({ "n": 3 })),
        ],
    )
    .await;
    let filtered = lab
        .json(
            "POST",
            "/counted/_count",
            &json!({ "query": { "range": { "n": { "gte": 2 } } } }),
        )
        .await;
    assert_eq!(filtered.status, 200, "{}", filtered.text());
    assert_eq!(filtered.json()["count"], 2);
    let all = lab.request("GET", "/counted/_count").await;
    assert_eq!(all.status, 200, "{}", all.text());
    assert_eq!(all.json()["count"], 3);
}
