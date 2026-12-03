//! `023` Increment 9 — ingest pipelines, processors and stored scripts
//! (`T165`–`T173`, `T180`; `FR-OS-1101`–`FR-OS-1108`).
//!
//! Every test drives the shipped handler over a real loopback TCP socket and
//! the real [`spacestorage_search::index::IndexEngine`]. `_simulate` is compared
//! against the `_source` a real write stores, so the two cannot diverge.

#![cfg(feature = "opensearch")]

mod support;

use serde_json::{json, Value};
use support::os_live::OsLab;

async fn create_index(lab: &OsLab, index: &str) {
    let reply = lab.json("PUT", &format!("/{index}"), &json!({})).await;
    assert_eq!(reply.status, 200, "{}", reply.text());
}

async fn get_source(lab: &OsLab, index: &str, id: &str) -> Value {
    let reply = lab.request("GET", &format!("/{index}/_doc/{id}")).await;
    assert_eq!(reply.status, 200, "{}", reply.text());
    reply.json()["_source"].clone()
}

#[tokio::test]
async fn os_ingest_pipeline_crud_and_listing() {
    let lab = OsLab::boot().await;
    let pipeline = json!({
        "description": "rename the message",
        "processors": [
            {"rename": {"field": "message", "target_field": "event"}},
            {"set": {"field": "ingested", "value": true}}
        ]
    });
    let put = lab.json("PUT", "/_ingest/pipeline/p1", &pipeline).await;
    assert_eq!(put.status, 200, "{}", put.text());
    assert_eq!(put.json()["acknowledged"], true);

    let list = lab.request("GET", "/_ingest/pipeline").await;
    assert_eq!(list.status, 200, "{}", list.text());
    let listed = list.json();
    assert_eq!(listed["p1"]["description"], "rename the message");
    assert_eq!(listed["p1"]["processors"].as_array().unwrap().len(), 2);

    let get = lab.request("GET", "/_ingest/pipeline/p1").await;
    assert_eq!(get.status, 200, "{}", get.text());
    assert_eq!(get.json()["description"], "rename the message");

    let delete = lab.request("DELETE", "/_ingest/pipeline/p1").await;
    assert_eq!(delete.status, 200, "{}", delete.text());
    assert!(lab.request("GET", "/_ingest/pipeline/p1").await.status == 404);
    assert_eq!(
        lab.request("GET", "/_ingest/pipeline").await.json(),
        json!({})
    );
}

#[tokio::test]
async fn os_ingest_simulate_matches_the_stored_source() {
    let lab = OsLab::boot().await;
    create_index(&lab, "logs").await;
    let pipeline = json!({
        "processors": [
            {"trim": {"field": "kind"}},
            {"uppercase": {"field": "kind"}},
            {"convert": {"field": "n", "type": "integer"}},
            {"rename": {"field": "message", "target_field": "event"}},
            {"append": {"field": "tags", "value": "c"}},
            {"join": {"field": "tags", "separator": "-"}},
            {"gsub": {"field": "event", "pattern": "\\s+", "replacement": " "}},
            {"remove": {"field": "drop_me"}},
            {"set": {"field": "pipeline", "value": "p1"}}
        ]
    });
    assert_eq!(
        lab.json("PUT", "/_ingest/pipeline/p1", &pipeline).await.status,
        200
    );

    let source = json!({
        "message": "hello   world",
        "kind": " BOOK ",
        "n": "42",
        "tags": ["a", "b"],
        "drop_me": 1
    });
    let simulated = lab
        .json(
            "POST",
            "/_ingest/pipeline/p1/_simulate",
            &json!({"docs": [{"_source": source.clone()}]}),
        )
        .await;
    assert_eq!(simulated.status, 200, "{}", simulated.text());
    let simulated_source = simulated.json()["docs"][0]["doc"]["_source"].clone();
    assert_eq!(simulated_source["kind"], "BOOK");
    assert_eq!(simulated_source["n"], 42);
    assert_eq!(simulated_source["tags"], "a-b-c");
    assert_eq!(simulated_source["event"], "hello world");
    assert!(simulated_source.get("drop_me").is_none());

    let write = lab
        .json(
            "PUT",
            "/logs/_doc/1?pipeline=p1&refresh=true",
            &source,
        )
        .await;
    assert_eq!(write.status, 201, "{}", write.text());
    assert_eq!(get_source(&lab, "logs", "1").await, simulated_source);
    assert!(simulated.json()["docs"][0]["doc"].get("_index").is_some());
}

#[tokio::test]
async fn os_ingest_on_failure_recovers_and_traces_each_processor() {
    let lab = OsLab::boot().await;
    let pipeline = json!({
        "processors": [
            {"fail": {"message": "boom"}, "tag": "first", "ignore_failure": true},
            {"fail": {"message": "boom"}, "tag": "second", "on_failure": [
                {"set": {"field": "recovered", "value": true}}
            ]},
            {"set": {"field": "after", "value": 1}}
        ]
    });
    let reply = lab
        .json(
            "POST",
            "/_ingest/pipeline/_simulate?verbose=true",
            &json!({
                "pipeline": pipeline,
                "docs": [{"_source": {"seed": 1}}],
            }),
        )
        .await;
    assert_eq!(reply.status, 200, "{}", reply.text());
    let doc = reply.json()["docs"][0]["doc"].clone();
    assert_eq!(doc["_source"]["recovered"], true);
    assert_eq!(doc["_source"]["after"], 1);
    let trace = doc["processor_results"].as_array().expect("trace");
    assert_eq!(trace.len(), 4, "{trace:?}");
    assert_eq!(trace[0]["tag"], "first");
    assert_eq!(trace[0]["status"], "error");
    assert_eq!(trace[1]["tag"], "second");
    assert_eq!(trace[1]["status"], "error");
    assert_eq!(trace[2]["processor_type"], "set");
    assert_eq!(trace[2]["status"], "success");
    assert_eq!(trace[3]["status"], "success");

    // An unhandled failure is reported on the document, naming the tag.
    let refused = lab
        .json(
            "POST",
            "/_ingest/pipeline/_simulate",
            &json!({
                "pipeline": {"processors": [{"fail": {"message": "boom"}, "tag": "loud"}]},
                "docs": [{"_source": {}}],
            }),
        )
        .await;
    assert_eq!(refused.status, 200, "{}", refused.text());
    let reason = refused.json()["docs"][0]["doc"]["error"]["reason"]
        .as_str()
        .unwrap_or_default()
        .to_string();
    assert!(reason.contains("loud"), "{reason}");
}

#[tokio::test]
async fn os_ingest_unknown_processor_and_grok_pattern_are_refused() {
    let lab = OsLab::boot().await;
    let unknown = lab
        .json(
            "PUT",
            "/_ingest/pipeline/bad",
            &json!({"processors": [{"nope": {"field": "x"}}]}),
        )
        .await;
    assert_eq!(unknown.status, 400, "{}", unknown.text());
    assert!(unknown.error_reason().contains("nope"), "{}", unknown.text());
    assert_eq!(
        lab.request("GET", "/_ingest/pipeline/bad").await.status,
        404
    );

    let grok = lab
        .json(
            "PUT",
            "/_ingest/pipeline/bad-grok",
            &json!({"processors": [
                {"grok": {"field": "m", "match": {"m": "%{NOPE:x}"}}}
            ]}),
        )
        .await;
    assert_eq!(grok.status, 400, "{}", grok.text());
    assert!(grok.error_reason().contains("NOPE"), "{}", grok.text());

    // A processor that needs external data is refused by name, not ignored.
    let external = lab
        .json(
            "PUT",
            "/_ingest/pipeline/geo",
            &json!({"processors": [{"geoip": {"field": "ip"}}]}),
        )
        .await;
    assert_eq!(external.status, 400, "{}", external.text());
    assert!(external.error_reason().contains("geoip"), "{}", external.text());
}

#[tokio::test]
async fn os_ingest_pipeline_runs_on_bulk_and_reindex() {
    let lab = OsLab::boot().await;
    create_index(&lab, "src").await;
    create_index(&lab, "dst").await;
    let pipeline = json!({
        "processors": [
            {"set": {"field": "stamped", "value": "yes"}},
            {"convert": {"field": "n", "type": "long"}}
        ]
    });
    assert_eq!(
        lab.json("PUT", "/_ingest/pipeline/p1", &pipeline).await.status,
        200
    );

    let bulk = lab
        .ndjson(
            "/_bulk?pipeline=p1&refresh=true",
            "{\"index\":{\"_index\":\"src\",\"_id\":\"1\"}}\n{\"n\":\"7\"}\n\
             {\"index\":{\"_index\":\"src\",\"_id\":\"2\"}}\n{\"n\":\"8\"}\n",
        )
        .await;
    assert_eq!(bulk.status, 200, "{}", bulk.text());
    assert!(bulk.json()["errors"] == false, "{}", bulk.text());
    assert_eq!(get_source(&lab, "src", "1").await["stamped"], "yes");
    assert_eq!(get_source(&lab, "src", "2").await["n"], 8);

    let reindex = lab
        .json(
            "POST",
            "/_reindex?refresh=true",
            &json!({
                "source": {"index": "src"},
                "dest": {"index": "dst", "pipeline": "p1"},
            }),
        )
        .await;
    assert_eq!(reindex.status, 200, "{}", reindex.text());
    let body = reindex.json();
    assert_eq!(body["created"], 2, "{}", body);
    assert_eq!(body["failures"].as_array().unwrap().len(), 0);
    assert_eq!(get_source(&lab, "dst", "1").await["stamped"], "yes");
    assert_eq!(get_source(&lab, "dst", "2").await["n"], 8);

    let query = lab
        .json(
            "GET",
            "/_reindex",
            &json!({"source": {"index": "src"}, "dest": {"index": "dst"}}),
        )
        .await;
    assert_eq!(query.status, 405, "{}", query.text());
}

#[tokio::test]
async fn os_ingest_missing_pipeline_is_refused_by_name() {
    let lab = OsLab::boot().await;
    create_index(&lab, "logs").await;
    let reply = lab
        .json(
            "PUT",
            "/logs/_doc/1?pipeline=missing&refresh=true",
            &json!({"message": "kept"}),
        )
        .await;
    assert_eq!(reply.status, 400, "{}", reply.text());
    assert!(reply.error_reason().contains("missing"), "{}", reply.text());
    assert_eq!(
        lab.request("GET", "/logs/_doc/1").await.status,
        404
    );
}

#[tokio::test]
async fn os_ingest_definition_and_nodes_listing_survive_restart() {
    let mut lab = OsLab::boot().await;
    assert_eq!(
        lab.json(
            "PUT",
            "/_ingest/pipeline/keep",
            &json!({"processors": [{"set": {"field": "kept", "value": true}}]}),
        )
        .await
        .status,
        200
    );

    let nodes = lab.request("GET", "/_nodes/ingest").await;
    assert_eq!(nodes.status, 200, "{}", nodes.text());
    let body = nodes.json();
    let node = body["nodes"].as_object().expect("nodes");
    let ingest = &node.values().next().expect("one node")["ingest"];
    let processors: Vec<&str> = ingest["processors"]
        .as_array()
        .expect("processors")
        .iter()
        .filter_map(|entry| entry["type"].as_str())
        .collect();
    for expected in ["set", "rename", "grok", "script", "date_index_name"] {
        assert!(processors.contains(&expected), "missing {expected}: {processors:?}");
    }
    assert!(ingest["pipelines"].get("keep").is_some());

    lab.restart().await;

    let get = lab.request("GET", "/_ingest/pipeline/keep").await;
    assert_eq!(get.status, 200, "{}", get.text());
    let simulated = lab
        .json(
            "POST",
            "/_ingest/pipeline/keep/_simulate",
            &json!({"docs": [{"_source": {}}]}),
        )
        .await;
    assert_eq!(simulated.status, 200, "{}", simulated.text());
    assert_eq!(
        simulated.json()["docs"][0]["doc"]["_source"]["kept"],
        true
    );
}

#[tokio::test]
async fn os_ingest_script_processor_is_bounded_at_write_time() {
    let lab = OsLab::boot().await;
    let refused = lab
        .json(
            "PUT",
            "/_ingest/pipeline/loop",
            &json!({"processors": [{"script": {"source": "for (;;) {}"}}]}),
        )
        .await;
    assert_eq!(refused.status, 400, "{}", refused.text());
    assert!(refused.error_reason().contains("byte ["), "{}", refused.text());
    assert_eq!(
        lab.request("GET", "/_ingest/pipeline/loop").await.status,
        404
    );

    let accepted = lab
        .json(
            "PUT",
            "/_ingest/pipeline/patched",
            &json!({"processors": [
                {"script": {"source": "params.not_set"}},
                {"set": {"field": "after", "value": true}}
            ]}),
        )
        .await;
    assert_eq!(accepted.status, 200, "{}", accepted.text());
    let simulated = lab
        .json(
            "POST",
            "/_ingest/pipeline/patched/_simulate",
            &json!({"docs": [{"_source": {}}]}),
        )
        .await;
    assert_eq!(simulated.status, 200, "{}", simulated.text());
    assert_eq!(simulated.json()["docs"][0]["doc"]["_source"]["after"], true);
}

#[tokio::test]
async fn os_scripts_crud_and_restart() {
    let mut lab = OsLab::boot().await;
    let put = lab
        .json(
            "PUT",
            "/_scripts/score1?context=query",
            &json!({"script": {"lang": "painless", "source": "_score + 1"}}),
        )
        .await;
    assert_eq!(put.status, 200, "{}", put.text());
    let get = lab.request("GET", "/_scripts/score1").await;
    assert_eq!(get.status, 200, "{}", get.text());
    assert_eq!(get.json()["found"], true);

    let unbounded = lab
        .json(
            "PUT",
            "/_scripts/loop",
            &json!({"script": {"source": "while (true) {}"}}),
        )
        .await;
    assert_eq!(unbounded.status, 400, "{}", unbounded.text());

    lab.restart().await;

    let get = lab.request("GET", "/_scripts/score1").await;
    assert_eq!(get.status, 200, "{}", get.text());
    assert_eq!(get.json()["found"], true);

    let delete = lab.request("DELETE", "/_scripts/score1").await;
    assert_eq!(delete.status, 200, "{}", delete.text());
    assert_eq!(
        lab.request("GET", "/_scripts/score1").await.status,
        404
    );

}

#[tokio::test]
async fn os_probe_painless_execute() {
    let lab = OsLab::boot().await;
    let execute = lab
        .json(
            "POST",
            "/_scripts/painless/_execute",
            &json!({"script": {"source": "1 + 1"}}),
        )
        .await;
    assert_eq!(execute.status, 400, "{}", execute.text());
    assert!(
        execute.error_reason().contains("OS-D14-005"),
        "{}",
        execute.text()
    );
}

#[tokio::test]
async fn os_probe_ingest_external() {
    let lab = OsLab::boot().await;
    for kind in ["enrich", "geoip", "user_agent"] {
        let reply = lab
            .json(
                "PUT",
                &format!("/_ingest/pipeline/{kind}"),
                &json!({"processors": [{kind: {"field": "x"}}]}),
            )
            .await;
        assert_eq!(reply.status, 400, "{}: {}", kind, reply.text());
        assert!(
            reply.error_reason().contains(kind),
            "{}: {}",
            kind,
            reply.text()
        );
    }
}
