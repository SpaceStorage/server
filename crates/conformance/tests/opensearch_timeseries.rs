//! `023` T151: the Increment-7 time-series suite (`FR-OS-901`…`912`).
//!
//! Every case drives the real handler over loopback HTTP and the real search
//! engine. The `date_histogram` projection is compared with both an independent
//! per-window reduction of the fixture and the real `021` `aggregate_window`
//! result, so a DSL-only agreement cannot pass.

#![cfg(feature = "opensearch")]

mod support;

use std::collections::BTreeMap;

use serde_json::{json, Value};
use support::os_live::{
    tsds_create_body, tsds_documents, tsds_expected_windows, tsds_native_windows, OsLab, Reply,
};

const MINUTE: i64 = 60_000;

async fn create(lab: &OsLab, index: &str, body: Value) -> Reply {
    lab.json("PUT", &format!("/{index}"), &body).await
}

async fn put_doc(lab: &OsLab, index: &str, id: &str, body: Value) -> Reply {
    lab.json("PUT", &format!("/{index}/_doc/{id}?refresh=true"), &body)
        .await
}

async fn search(lab: &OsLab, index: &str, body: Value) -> Reply {
    lab.json("POST", &format!("/{index}/_search"), &body).await
}

fn histogram_body(metrics: Value) -> Value {
    json!({
        "size": 0,
        "query": { "match_all": {} },
        "aggs": {
            "by_minute": {
                "date_histogram": { "field": "@timestamp", "fixed_interval": "1m" },
                "aggs": metrics,
            }
        }
    })
}

struct Bucket {
    doc_count: u64,
    values: BTreeMap<String, f64>,
}

fn buckets(reply: &Reply) -> BTreeMap<i64, Bucket> {
    assert_eq!(reply.status, 200, "{}", reply.text());
    let rows = reply.json()["aggregations"]["by_minute"]["buckets"]
        .as_array()
        .unwrap_or_else(|| panic!("no buckets: {}", reply.text()))
        .clone();
    let mut out = BTreeMap::new();
    for row in rows {
        let key = row["key"].as_i64().expect("integer bucket key");
        let mut values = BTreeMap::new();
        if let Some(object) = row.as_object() {
            for (name, value) in object {
                if matches!(name.as_str(), "key" | "key_as_string" | "doc_count") {
                    continue;
                }
                values.insert(name.clone(), metric_value(value));
            }
        }
        out.insert(
            key,
            Bucket {
                doc_count: row["doc_count"].as_u64().expect("doc_count"),
                values,
            },
        );
    }
    out
}

fn metric_value(value: &Value) -> f64 {
    match value.get("value") {
        Some(Value::Number(number)) => number.as_f64().expect("numeric value"),
        Some(Value::Null) => f64::NAN,
        other => panic!("unexpected metric payload {other:?}"),
    }
}

fn assert_close(actual: f64, expected: f64, context: &str) {
    let tolerance = 1e-9 * expected.abs().max(1.0);
    assert!(
        (actual - expected).abs() <= tolerance,
        "{context}: actual [{actual}] expected [{expected}]"
    );
}

#[tokio::test]
async fn os_tsds_create_validate() {
    let lab = OsLab::boot().await;
    let reply = create(&lab, "metrics", tsds_create_body()).await;
    assert_eq!(reply.status, 200, "{}", reply.text());

    let settings = lab
        .json("GET", "/metrics", &Value::Null)
        .await
        .json()["settings"]["index"]
        .clone();
    assert_eq!(settings["mode"], "time_series", "{settings}");
    assert_eq!(settings["routing_path"], json!(["host", "region"]), "{settings}");
    assert_eq!(
        settings["time_series"]["start_time"],
        json!(1_704_067_200_000i64),
        "{settings}"
    );
    assert_eq!(
        settings["time_series"]["end_time"],
        json!(1_704_153_600_000i64),
        "{settings}"
    );
    assert_eq!(settings["tsds"]["stream"], "metrics", "{settings}");
    assert_eq!(settings["tsds"]["generation"], 1, "{settings}");
    assert_eq!(
        settings["tsds"]["write_index"],
        ".ds-metrics-2024.01.01-000001",
        "{settings}"
    );

    // The mapping reports the real `date_nanos` type and the designations.
    let mappings = lab
        .json("GET", "/metrics", &Value::Null)
        .await
        .json()["mappings"]
        .clone();
    assert_eq!(
        mappings["properties"]["@timestamp"]["type"],
        "date_nanos",
        "{mappings}"
    );
    assert_eq!(
        mappings["properties"]["host"]["time_series_dimension"],
        true,
        "{mappings}"
    );
    assert_eq!(
        mappings["properties"]["latency"]["time_series_metric"],
        "gauge",
        "{mappings}"
    );

    // A document inside the declared bounds is accepted.
    let reply = put_doc(
        &lab,
        "metrics",
        "ok",
        json!({
            "@timestamp": "2024-01-01T00:00:00.123456789Z",
            "host": "a",
            "region": "eu",
            "latency": 1.5,
            "requests": 1,
        }),
    )
    .await;
    assert_eq!(reply.status, 201, "{}", reply.text());
}

#[tokio::test]
async fn os_tsds_dimension_metric_refusals() {
    let lab = OsLab::boot().await;

    // Time-series parameters without `index.mode: time_series`.
    let reply = create(
        &lab,
        "no-mode",
        json!({
            "mappings": { "properties": {
                "@timestamp": { "type": "date" },
                "host": { "type": "keyword", "time_series_dimension": true },
                "v": { "type": "double", "time_series_metric": "gauge" }
            }}
        }),
    )
    .await;
    assert_eq!(reply.status, 400, "{}", reply.text());
    assert!(reply.error_reason().contains("[tsds_mode_required]"), "{}", reply.error_reason());

    // A text field cannot be a dimension.
    let reply = create(
        &lab,
        "bad-dim",
        json!({
            "settings": { "index": { "mode": "time_series" } },
            "mappings": { "properties": {
                "@timestamp": { "type": "date" },
                "message": { "type": "text", "time_series_dimension": true },
                "v": { "type": "double", "time_series_metric": "gauge" }
            }}
        }),
    )
    .await;
    assert_eq!(reply.status, 400, "{}", reply.text());
    assert!(reply.error_reason().contains("[tsds_dimension_type]"), "{}", reply.error_reason());

    // A TSDS needs at least one metric.
    let reply = create(
        &lab,
        "no-metric",
        json!({
            "settings": { "index": { "mode": "time_series" } },
            "mappings": { "properties": {
                "@timestamp": { "type": "date" },
                "host": { "type": "keyword", "time_series_dimension": true }
            }}
        }),
    )
    .await;
    assert_eq!(reply.status, 400, "{}", reply.text());
    assert!(reply.error_reason().contains("[tsds_metric_missing]"), "{}", reply.error_reason());

    // A TSDS needs `@timestamp`.
    let reply = create(
        &lab,
        "no-timestamp",
        json!({
            "settings": { "index": { "mode": "time_series" } },
            "mappings": { "properties": {
                "host": { "type": "keyword", "time_series_dimension": true },
                "v": { "type": "double", "time_series_metric": "gauge" }
            }}
        }),
    )
    .await;
    assert_eq!(reply.status, 400, "{}", reply.text());
    assert!(reply.error_reason().contains("[tsds_timestamp_missing]"), "{}", reply.error_reason());

    assert_eq!(create(&lab, "metrics", tsds_create_body()).await.status, 200);

    // A new dimension would change the routing path: refused by name.
    let reply = lab
        .json(
            "PUT",
            "/metrics/_mapping",
            &json!({ "properties": { "zone": { "type": "keyword", "time_series_dimension": true } } }),
        )
        .await;
    assert_eq!(reply.status, 400, "{}", reply.text());
    assert!(reply.error_reason().contains("[tsds_dimension_change]"), "{}", reply.error_reason());

    // A metric retype is refused by name.
    let reply = lab
        .json(
            "PUT",
            "/metrics/_mapping",
            &json!({ "properties": { "latency": { "type": "long", "time_series_metric": "gauge" } } }),
        )
        .await;
    assert_eq!(reply.status, 400, "{}", reply.text());
    assert!(
        reply.error_reason().contains("[tsds_metric_type_change]"),
        "{}",
        reply.error_reason()
    );

    // A document without `@timestamp` is refused naming the field.
    let reply = put_doc(
        &lab,
        "metrics",
        "no-ts",
        json!({ "host": "a", "region": "eu", "latency": 1.0, "requests": 1 }),
    )
    .await;
    assert_eq!(reply.status, 400, "{}", reply.text());
    assert!(reply.error_reason().contains("[tsds_timestamp_missing]"), "{}", reply.error_reason());

    // A document before `start_time` is refused as out of bounds.
    let reply = put_doc(
        &lab,
        "metrics",
        "early",
        json!({
            "@timestamp": "2023-12-31T23:59:59Z",
            "host": "a",
            "region": "eu",
            "latency": 1.0,
            "requests": 1,
        }),
    )
    .await;
    assert_eq!(reply.status, 400, "{}", reply.text());
    assert!(
        reply.error_reason().contains("[tsds_timestamp_out_of_bounds]"),
        "{}",
        reply.error_reason()
    );
}

#[tokio::test]
async fn os_tsds_date_histogram_matches_native() {
    let lab = OsLab::boot().await;
    assert_eq!(create(&lab, "metrics", tsds_create_body()).await.status, 200);
    for (id, doc) in tsds_documents() {
        let reply = put_doc(&lab, "metrics", &id, doc).await;
        assert_eq!(reply.status, 201, "{id}: {}", reply.text());
    }

    let reply = search(
        &lab,
        "metrics",
        histogram_body(json!({
            "sum_requests": { "sum": { "field": "requests" } },
            "avg_latency": { "avg": { "field": "latency" } },
            "min_latency": { "min": { "field": "latency" } },
            "max_latency": { "max": { "field": "latency" } },
            "count_requests": { "value_count": { "field": "requests" } },
        })),
    )
    .await;
    let actual = buckets(&reply);

    // DSL vs the independent per-window reduction.
    for (metric, kind, agg) in [
        ("requests", spacestorage_query::AggFn::Sum, "sum_requests"),
        ("latency", spacestorage_query::AggFn::Min, "min_latency"),
        ("latency", spacestorage_query::AggFn::Max, "max_latency"),
        ("requests", spacestorage_query::AggFn::Count, "count_requests"),
    ] {
        let expected = tsds_expected_windows(metric, MINUTE, kind.clone(), None);
        assert_eq!(actual.len(), expected.len(), "{agg} bucket count");
        for (window, expected) in expected {
            let bucket = actual.get(&window).unwrap_or_else(|| panic!("{agg} window {window}"));
            assert_close(
                *bucket.values.get(agg).expect("metric"),
                expected,
                &format!("{agg} window {window}"),
            );
        }
    }
    // `avg` is sum/count, never a mean of per-series means.
    let sums = tsds_expected_windows("latency", MINUTE, spacestorage_query::AggFn::Sum, None);
    let counts = tsds_expected_windows("latency", MINUTE, spacestorage_query::AggFn::Count, None);
    for (window, sum) in sums {
        let expected = sum / counts[&window];
        let bucket = actual.get(&window).expect("avg window");
        assert_close(
            *bucket.values.get("avg_latency").expect("avg"),
            expected,
            &format!("avg window {window}"),
        );
    }
    assert_eq!(
        actual.values().map(|bucket| bucket.doc_count).collect::<Vec<_>>(),
        vec![3, 2, 2, 1]
    );

    // DSL vs the real `021` `aggregate_window` result.
    for (metric, kind, agg) in [
        ("requests", spacestorage_query::AggFn::Sum, "sum_requests"),
        ("latency", spacestorage_query::AggFn::Min, "min_latency"),
        ("latency", spacestorage_query::AggFn::Max, "max_latency"),
        ("requests", spacestorage_query::AggFn::Count, "count_requests"),
    ] {
        let native = tsds_native_windows(metric, MINUTE, kind).await;
        for (window, expected) in native {
            let bucket = actual.get(&window).expect("native window");
            assert_close(
                *bucket.values.get(agg).expect("metric"),
                expected,
                &format!("native {agg} window {window}"),
            );
        }
    }

    // A term filter on a dimension narrows the native selector.
    let reply = search(
        &lab,
        "metrics",
        json!({
            "size": 0,
            "query": { "term": { "host": "a" } },
            "aggs": { "by_minute": {
                "date_histogram": {
                    "field": "@timestamp", "fixed_interval": "1m", "min_doc_count": 1
                },
                "aggs": { "sum_latency": { "sum": { "field": "latency" } } }
            }}
        }),
    )
    .await;
    let actual = buckets(&reply);
    let expected = tsds_expected_windows(
        "latency",
        MINUTE,
        spacestorage_query::AggFn::Sum,
        Some("a"),
    );
    assert_eq!(actual.len(), expected.len(), "{}", reply.text());
    for (window, expected) in expected {
        assert_close(
            *actual[&window].values.get("sum_latency").expect("sum"),
            expected,
            &format!("filtered window {window}"),
        );
    }
}

#[tokio::test]
async fn os_tsds_search_envelope() {
    let lab = OsLab::boot().await;
    assert_eq!(create(&lab, "metrics", tsds_create_body()).await.status, 200);
    for (id, doc) in tsds_documents() {
        assert_eq!(put_doc(&lab, "metrics", &id, doc).await.status, 201);
    }
    let reply = search(
        &lab,
        "metrics",
        histogram_body(json!({ "max_latency": { "max": { "field": "latency" } } })),
    )
    .await;
    assert_eq!(reply.status, 200, "{}", reply.text());
    let body = reply.json();
    assert!(body.get("took").is_some(), "{body}");
    assert_eq!(body["timed_out"], false, "{body}");
    assert_eq!(body["_shards"]["total"], 1, "{body}");
    assert_eq!(body["_shards"]["successful"], 1, "{body}");
    assert_eq!(body["_shards"]["failed"], 0, "{body}");
    assert_eq!(body["hits"]["total"]["value"], 8, "{body}");
    assert_eq!(body["hits"]["total"]["relation"], "eq", "{body}");
    assert_eq!(body["hits"]["hits"], json!([]), "{body}");
    let rows = body["aggregations"]["by_minute"]["buckets"].as_array().unwrap();
    assert_eq!(rows.len(), 4, "{body}");
    assert_eq!(rows[0]["key"], 1_704_067_200_000i64, "{body}");
    assert_eq!(
        rows[0]["key_as_string"],
        "2024-01-01T00:00:00.000Z",
        "{body}"
    );
    assert_eq!(rows[0]["max_latency"]["value"], 40.0, "{body}");

    // A page of hits is not part of the date_histogram envelope.
    let mut paged = histogram_body(json!({ "max_latency": { "max": { "field": "latency" } } }));
    paged["size"] = json!(5);
    let reply = search(&lab, "metrics", paged).await;
    assert_eq!(reply.status, 400, "{}", reply.text());
    assert!(reply.error_reason().contains("[dsl_size]"), "{}", reply.error_reason());

    // A nested bucket aggregation is refused by name.
    let reply = search(
        &lab,
        "metrics",
        histogram_body(json!({ "hosts": { "terms": { "field": "host" } } })),
    )
    .await;
    assert_eq!(reply.status, 400, "{}", reply.text());
    assert!(reply.error_reason().contains("[dsl_metric]"), "{}", reply.error_reason());
}

#[tokio::test]
async fn os_date_nanos_roundtrip() {
    let lab = OsLab::boot().await;
    assert_eq!(
        create(
            &lab,
            "nanos",
            json!({ "mappings": { "properties": { "ts": { "type": "date_nanos" } } } })
        )
        .await
        .status,
        200
    );
    for (id, ts) in [
        ("later", "2024-01-01T00:00:00.123456789Z"),
        ("earlier", "2024-01-01T00:00:00.123456788Z"),
    ] {
        let reply = put_doc(&lab, "nanos", id, json!({ "ts": ts })).await;
        assert_eq!(reply.status, 201, "{id}: {}", reply.text());
    }

    let reply = search(
        &lab,
        "nanos",
        json!({ "query": { "match_all": {} }, "sort": [{ "ts": { "order": "asc" } }] }),
    )
    .await;
    assert_eq!(reply.status, 200, "{}", reply.text());
    let hits = reply.json()["hits"]["hits"].as_array().unwrap().clone();
    assert_eq!(hits[0]["_id"], "earlier", "{}", reply.text());
    assert_eq!(hits[1]["_id"], "later", "{}", reply.text());
    assert_eq!(hits[0]["sort"][0], json!(1_704_067_200_123_456_788i64));
    assert_eq!(hits[1]["sort"][0], json!(1_704_067_200_123_456_789i64));
    // `_source` keeps the client's nine fraction digits verbatim.
    assert_eq!(
        hits[1]["_source"]["ts"],
        "2024-01-01T00:00:00.123456789Z",
        "{}",
        reply.text()
    );

    // Descending order is the exact reverse, still without millisecond rounding.
    let reply = search(
        &lab,
        "nanos",
        json!({ "query": { "match_all": {} }, "sort": [{ "ts": { "order": "desc" } }] }),
    )
    .await;
    let hits = reply.json()["hits"]["hits"].as_array().unwrap().clone();
    assert_eq!(hits[0]["_id"], "later");
    assert_eq!(hits[1]["_id"], "earlier");
}

#[tokio::test]
async fn os_date_nanos_millisecond_equivalence() {
    let lab = OsLab::boot().await;
    // The same text goes into a `date` field and a `date_nanos` field.
    for (index, ty) in [("millis", "date"), ("nanos", "date_nanos")] {
        assert_eq!(
            create(
                &lab,
                index,
                json!({ "mappings": { "properties": { "ts": { "type": ty } } } })
            )
            .await
            .status,
            200
        );
        assert_eq!(
            put_doc(&lab, index, "1", json!({ "ts": "2024-01-01T00:00:00.123456789Z" }))
                .await
                .status,
            201
        );
    }
    let sorted = |value: &Reply| value.json()["hits"]["hits"][0]["sort"][0].clone();

    let date_reply = search(
        &lab,
        "millis",
        json!({ "query": { "match_all": {} }, "sort": [{ "ts": { "order": "asc" } }] }),
    )
    .await;
    let nanos_reply = search(
        &lab,
        "nanos",
        json!({ "query": { "match_all": {} }, "sort": [{ "ts": { "order": "asc" } }] }),
    )
    .await;
    // `date` keeps the frozen millisecond value and the legacy `f64`-shaped
    // sort number of the `021` path, unchanged by this feature…
    assert_eq!(sorted(&date_reply), json!(1_704_067_200_123.0));
    // …and `date_nanos` keeps all nine digits.
    assert_eq!(sorted(&nanos_reply), json!(1_704_067_200_123_456_789i64));
}

#[tokio::test]
async fn os_tsds_manifest_generation() {
    let lab = OsLab::boot().await;
    assert_eq!(create(&lab, "metrics", tsds_create_body()).await.status, 200);
    assert_eq!(
        create(&lab, "plain", json!({ "mappings": { "properties": { "x": { "type": "long" } } } }))
            .await
            .status,
        200
    );
    let metrics_uuid = lab
        .json("GET", "/metrics", &Value::Null)
        .await
        .json()["settings"]["index"]["uuid"]
        .as_str()
        .expect("index uuid")
        .to_string();
    let plain_uuid = lab
        .json("GET", "/plain", &Value::Null)
        .await
        .json()["settings"]["index"]["uuid"]
        .as_str()
        .expect("index uuid")
        .to_string();
    let manifest_path = |uuid: &str| {
        lab.data
            .join("ns")
            .join("demo")
            .join(uuid)
            .join("search")
            .join(uuid)
            .join("00000")
            .join("manifest.json")
    };
    let read_manifest = |uuid: &str| -> Value {
        let path = manifest_path(uuid);
        serde_json::from_str(
            &std::fs::read_to_string(&path)
                .unwrap_or_else(|error| panic!("read {}: {error}", path.display())),
        )
        .expect("manifest is JSON")
    };

    let manifest = read_manifest(&metrics_uuid);
    assert_eq!(manifest["tsds"]["stream"], "metrics", "{manifest}");
    assert_eq!(manifest["tsds"]["generation"], 1, "{manifest}");
    assert_eq!(
        manifest["tsds"]["write_index"],
        ".ds-metrics-2024.01.01-000001",
        "{manifest}"
    );
    // An ordinary index keeps the manifest shape it had before this field.
    let plain = read_manifest(&plain_uuid);
    assert!(
        plain.get("tsds").is_none(),
        "an ordinary manifest must not grow a tsds key: {plain}"
    );
}

#[tokio::test]
async fn os_probe_tsds_downsample() {
    let lab = OsLab::boot().await;
    let reply = create(
        &lab,
        "histogram-metric",
        json!({
            "settings": { "index": { "mode": "time_series",
                "time_series": { "start_time": "2024-01-01T00:00:00Z", "end_time": "2024-01-02T00:00:00Z" } } },
            "mappings": { "properties": {
                "@timestamp": { "type": "date_nanos" },
                "host": { "type": "keyword", "time_series_dimension": true },
                "latency": { "type": "histogram", "time_series_metric": "histogram" }
            }}
        }),
    )
    .await;
    assert_eq!(reply.status, 200, "{}", reply.text());

    let reply = search(
        &lab,
        "histogram-metric",
        histogram_body(json!({ "avg_latency": { "avg": { "field": "latency" } } })),
    )
    .await;
    assert_eq!(reply.status, 400, "{}", reply.text());
    assert!(
        reply.error_reason().contains("[dsl_histogram_metric]"),
        "{}",
        reply.error_reason()
    );
    assert!(
        reply.error_reason().contains("OS-D9-002"),
        "{}",
        reply.error_reason()
    );
}
