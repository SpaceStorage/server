//! `023` Increment 9 — SQL and PPL lowering onto the DSL plan (`T174`–`T178`,
//! `T180`; `FR-OS-1201`–`FR-OS-1209`).
//!
//! The same documents are read three ways: the DSL body, a SQL statement and a
//! PPL pipeline. The rows must match exactly, and `_explain` must render the
//! same `query`/`sort`/`size` the DSL path would send. A construct outside the
//! pinned subset is refused by name with its source position.

#![cfg(feature = "opensearch")]

mod support;

use serde_json::{json, Value};
use support::os_live::{OsLab, Reply};

async fn create(lab: &OsLab, index: &str) {
    let reply = lab
        .json(
            "PUT",
            &format!("/{index}"),
            &json!({
                "settings": {"number_of_replicas": 0},
                "mappings": {"properties": {
                    "level": {"type": "keyword"},
                    "host": {"type": "keyword"},
                    "bytes": {"type": "long"}
                }}
            }),
        )
        .await;
    assert_eq!(reply.status, 200, "{}", reply.text());
}

async fn seed(lab: &OsLab) {
    create(lab, "logs").await;
    let docs = [
        ("1", json!({"level": "error", "host": "a", "bytes": 10})),
        ("2", json!({"level": "error", "host": "b", "bytes": 30})),
        ("3", json!({"level": "error", "host": "a", "bytes": 20})),
        ("4", json!({"level": "info", "host": "a", "bytes": 50})),
        ("5", json!({"level": "error", "host": "a", "bytes": 40})),
    ];
    for (id, body) in docs {
        let reply = lab
            .json("PUT", &format!("/logs/_doc/{id}?refresh=true"), &body)
            .await;
        assert_eq!(reply.status, 201, "seed {id}: {}", reply.text());
    }
}

async fn sql(lab: &OsLab, statement: &str) -> Reply {
    lab.json("POST", "/_plugins/_sql", &json!({ "query": statement }))
        .await
}

async fn ppl(lab: &OsLab, statement: &str) -> Reply {
    lab.json("POST", "/_plugins/_ppl", &json!({ "query": statement }))
        .await
}

fn datarows(reply: &Reply) -> Vec<Value> {
    assert_eq!(reply.status, 200, "{}", reply.text());
    reply.json()["datarows"]
        .as_array()
        .expect("datarows")
        .clone()
}

fn column_names(reply: &Reply) -> Vec<String> {
    reply.json()["schema"]
        .as_array()
        .expect("schema")
        .iter()
        .map(|column| column["name"].as_str().expect("name").to_string())
        .collect()
}

#[tokio::test]
async fn os_sql_dsl_and_ppl_return_identical_rows() {
    let lab = OsLab::boot().await;
    seed(&lab).await;

    let dsl = lab
        .json(
            "POST",
            "/logs/_search",
            &json!({
                "query": {"term": {"level": "error"}},
                "sort": [{"bytes": {"order": "asc"}}],
                "size": 10,
                "_source": ["level", "bytes"]
            }),
        )
        .await;
    assert_eq!(dsl.status, 200, "{}", dsl.text());
    let dsl_rows: Vec<Value> = dsl.json()["hits"]["hits"]
        .as_array()
        .expect("hits")
        .iter()
        .map(|hit| json!([hit["_source"]["level"], hit["_source"]["bytes"]]))
        .collect();
    assert_eq!(dsl_rows.len(), 4, "{}", dsl.text());

    let sql_reply = sql(
        &lab,
        "SELECT level, bytes FROM logs WHERE level = 'error' ORDER BY bytes ASC LIMIT 10",
    )
    .await;
    assert_eq!(column_names(&sql_reply), vec!["level", "bytes"]);
    assert_eq!(datarows(&sql_reply), dsl_rows);

    let ppl_reply = ppl(
        &lab,
        "source=logs | where level='error' | fields level, bytes | sort bytes | head 10",
    )
    .await;
    assert_eq!(column_names(&ppl_reply), vec!["level", "bytes"]);
    assert_eq!(datarows(&ppl_reply), dsl_rows);
}

#[tokio::test]
async fn os_sql_explain_renders_the_dsl_plan() {
    let lab = OsLab::boot().await;
    seed(&lab).await;

    let sql_explain = lab
        .json(
            "POST",
            "/_plugins/_sql/_explain",
            &json!({"query": "SELECT level, bytes FROM logs WHERE level = 'error' ORDER BY bytes ASC LIMIT 4"}),
        )
        .await;
    assert_eq!(sql_explain.status, 200, "{}", sql_explain.text());
    let root = sql_explain.json()["root"].clone();
    assert_eq!(
        root["query"],
        json!({"term": {"level": {"value": "error"}}})
    );
    assert_eq!(root["sort"][0]["bytes"]["order"], "asc");
    assert_eq!(root["size"], 4);

    // PPL lowers onto the same plan, so its `_explain` root is identical.
    let ppl_explain = lab
        .json(
            "POST",
            "/_plugins/_ppl/_explain",
            &json!({"query": "source=logs | where level='error' | fields level, bytes | sort bytes | head 4"}),
        )
        .await;
    assert_eq!(ppl_explain.status, 200, "{}", ppl_explain.text());
    assert_eq!(ppl_explain.json()["root"], root);

    // The plan, not a source-text echo: executing it through the DSL returns
    // the same rows the SQL endpoint returned.
    let from_plan = lab.json("POST", "/logs/_search", &root).await;
    assert_eq!(from_plan.status, 200, "{}", from_plan.text());
    let planned_rows: Vec<Value> = from_plan.json()["hits"]["hits"]
        .as_array()
        .expect("hits")
        .iter()
        .map(|hit| json!([hit["_source"]["level"], hit["_source"]["bytes"]]))
        .collect();
    let sql_reply = sql(
        &lab,
        "SELECT level, bytes FROM logs WHERE level = 'error' ORDER BY bytes ASC LIMIT 4",
    )
    .await;
    assert_eq!(datarows(&sql_reply), planned_rows);
}

#[tokio::test]
async fn os_sql_group_by_having_matches_dsl_aggs() {
    let lab = OsLab::boot().await;
    seed(&lab).await;

    let dsl = lab
        .json(
            "POST",
            "/logs/_search",
            &json!({
                "query": {"term": {"level": "error"}},
                "size": 0,
                "aggs": {"group_0": {
                    "terms": {"field": "host", "size": 1000, "order": {"_count": "desc"}},
                    "aggs": {"total": {"sum": {"field": "bytes"}}}
                }}
            }),
        )
        .await;
    assert_eq!(dsl.status, 200, "{}", dsl.text());
    let buckets = dsl.json()["aggregations"]["group_0"]["buckets"]
        .as_array()
        .expect("buckets")
        .clone();
    let dsl_rows: Vec<Value> = buckets
        .iter()
        .map(|bucket| json!([bucket["key"], bucket["doc_count"], bucket["total"]["value"]]))
        .collect();
    assert_eq!(dsl_rows.len(), 2, "{}", dsl.text());

    let reply = sql(
        &lab,
        "SELECT host, COUNT(*) AS c, SUM(bytes) AS total FROM logs \
         WHERE level = 'error' GROUP BY host HAVING COUNT(*) >= 1 ORDER BY c DESC",
    )
    .await;
    assert_eq!(column_names(&reply), vec!["host", "c", "total"]);
    assert_eq!(datarows(&reply), dsl_rows, "sql body: {}", reply.json());

    let ppl_reply = ppl(
        &lab,
        "source=logs | where level='error' | stats count() as c, sum(bytes) as total by host | sort -c",
    )
    .await;
    assert_eq!(datarows(&ppl_reply), dsl_rows);

    // HAVING filters the real bucket rows: `b` has one document and drops out.
    let having = sql(
        &lab,
        "SELECT host, COUNT(*) AS c FROM logs WHERE level = 'error' \
         GROUP BY host HAVING COUNT(*) > 1",
    )
    .await;
    assert_eq!(datarows(&having), vec![json!(["a", 3])]);
    assert_eq!(having.json()["total"], 1);
}

#[tokio::test]
async fn os_sql_request_filter_lowers_onto_the_same_ast() {
    let lab = OsLab::boot().await;
    seed(&lab).await;

    let filtered = lab
        .json(
            "POST",
            "/_plugins/_sql",
            &json!({
                "query": "SELECT level, bytes FROM logs ORDER BY bytes ASC",
                "filter": {"term": {"host": "a"}},
            }),
        )
        .await;
    assert_eq!(filtered.status, 200, "{}", filtered.text());
    assert_eq!(
        datarows(&filtered),
        vec![
            json!(["error", 10]),
            json!(["error", 20]),
            json!(["error", 40]),
            json!(["info", 50]),
        ]
    );

    let refused = lab
        .json(
            "POST",
            "/_plugins/_sql",
            &json!({
                "query": "SELECT * FROM logs",
                "filter": {"script": {"script": "1 == 1"}},
            }),
        )
        .await;
    assert_eq!(refused.status, 400, "{}", refused.text());
    assert!(
        refused.error_reason().contains("script"),
        "{}",
        refused.text()
    );
}

#[tokio::test]
async fn os_sql_cursor_paginates_the_same_statement_and_closes() {
    let lab = OsLab::boot().await;
    seed(&lab).await;

    let full = sql(
        &lab,
        "SELECT level, bytes FROM logs ORDER BY bytes ASC LIMIT 100",
    )
    .await;
    let expected = datarows(&full);

    let mut body = json!({
        "query": "SELECT level, bytes FROM logs ORDER BY bytes ASC LIMIT 100",
        "fetch_size": 2
    });
    let mut collected = Vec::new();
    let mut pages = 0;
    loop {
        let reply = lab.json("POST", "/_plugins/_sql", &body).await;
        assert_eq!(reply.status, 200, "{}", reply.text());
        let value = reply.json();
        pages += 1;
        collected.extend(value["datarows"].as_array().cloned().unwrap_or_default());
        match value.get("cursor").and_then(Value::as_str) {
            Some(cursor) => {
                assert_eq!(value["size"], 2, "{}", value);
                body = json!({"cursor": cursor});
            }
            None => break,
        }
    }
    assert_eq!(pages, 3, "two full pages and the last page");
    assert_eq!(collected, expected);

    // A cursor carries its statement: sending a query with it is refused.
    let opened = lab
        .json(
            "POST",
            "/_plugins/_sql",
            &json!({"query": "SELECT level FROM logs ORDER BY bytes ASC LIMIT 100", "fetch_size": 2}),
        )
        .await;
    let cursor = opened.json()["cursor"].as_str().expect("cursor").to_string();
    let both = lab
        .json(
            "POST",
            "/_plugins/_sql",
            &json!({"cursor": cursor, "query": "SELECT level FROM logs"}),
        )
        .await;
    assert_eq!(both.status, 400, "{}", both.text());
    assert!(both.error_reason().contains("cursor"), "{}", both.text());

    let close = lab
        .json("POST", "/_plugins/_sql/close", &json!({"cursor": cursor}))
        .await;
    assert_eq!(close.status, 200, "{}", close.text());
    assert_eq!(close.json()["succeeded"], true);
    let closed_again = lab
        .json("POST", "/_plugins/_sql/close", &json!({"cursor": cursor}))
        .await;
    assert_eq!(closed_again.status, 400, "{}", closed_again.text());
    let used_closed = lab
        .json("POST", "/_plugins/_sql", &json!({"cursor": cursor}))
        .await;
    assert_eq!(used_closed.status, 400, "{}", used_closed.text());
    assert!(
        used_closed.error_reason().contains("cursor"),
        "{}",
        used_closed.text()
    );
}

#[tokio::test]
async fn os_sql_unsupported_constructs_are_named() {
    let lab = OsLab::boot().await;
    seed(&lab).await;

    let distinct = sql(&lab, "SELECT DISTINCT level FROM logs").await;
    assert_eq!(distinct.status, 400, "{}", distinct.text());
    assert_eq!(distinct.error_type(), "SemanticCheckException");
    assert!(distinct.error_reason().contains("distinct"), "{}", distinct.text());

    let join = sql(
        &lab,
        "SELECT logs.level FROM logs JOIN other ON logs.level = other.level",
    )
    .await;
    assert_eq!(join.status, 400, "{}", join.text());
    assert!(join.error_reason().to_lowercase().contains("join"), "{}", join.text());

    let scalar = sql(&lab, "SELECT upper(level) FROM logs").await;
    assert_eq!(scalar.status, 400, "{}", scalar.text());
    assert!(scalar.error_reason().contains("upper"), "{}", scalar.text());

    let parameters = lab
        .json(
            "POST",
            "/_plugins/_sql",
            &json!({"query": "SELECT * FROM logs", "parameters": []}),
        )
        .await;
    assert_eq!(parameters.status, 400, "{}", parameters.text());
    assert_eq!(parameters.error_type(), "SemanticCheckException");
    assert!(
        parameters.error_reason().contains("parameters"),
        "{}",
        parameters.text()
    );

    let time_zone = lab
        .json(
            "POST",
            "/_plugins/_sql",
            &json!({"query": "SELECT * FROM logs", "time_zone": "Europe/Moscow"}),
        )
        .await;
    assert_eq!(time_zone.status, 400, "{}", time_zone.text());
    assert!(
        time_zone.error_reason().contains("time_zone"),
        "{}",
        time_zone.text()
    );

    let format = lab
        .json(
            "POST",
            "/_plugins/_sql?format=jdbc",
            &json!({"query": "SELECT * FROM logs"}),
        )
        .await;
    assert_eq!(format.status, 400, "{}", format.text());
    assert!(format.error_reason().contains("jdbc"), "{}", format.text());

    let ppl_eval = ppl(&lab, "source=logs | eval x = 1").await;
    assert_eq!(ppl_eval.status, 400, "{}", ppl_eval.text());
    assert!(ppl_eval.error_reason().contains("eval"), "{}", ppl_eval.text());
    assert!(
        ppl_eval.error_reason().contains("position 14"),
        "{}",
        ppl_eval.text()
    );
}

#[tokio::test]
async fn os_sql_unknown_index_and_missing_statement_are_refused() {
    let lab = OsLab::boot().await;
    seed(&lab).await;

    let missing = sql(&lab, "SELECT * FROM nowhere").await;
    assert_eq!(missing.status, 404, "{}", missing.text());
    assert!(missing.error_reason().contains("nowhere"), "{}", missing.text());

    let empty = lab.json("POST", "/_plugins/_sql", &json!({})).await;
    assert_eq!(empty.status, 400, "{}", empty.text());
    assert!(empty.error_reason().contains("query"), "{}", empty.text());

    let unknown_member = lab
        .json(
            "POST",
            "/_plugins/_ppl",
            &json!({"query": "source=logs", "bogus": 1}),
        )
        .await;
    assert_eq!(unknown_member.status, 400, "{}", unknown_member.text());
    assert!(unknown_member.error_reason().contains("bogus"), "{}", unknown_member.text());
}
