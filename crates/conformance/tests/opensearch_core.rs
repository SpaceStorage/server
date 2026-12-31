//! `023` T067: the 37 named Increment-1 conformance tests
//! (`contracts/http-surface-increment1.md` §8).
//!
//! Every case is independent: a fresh [`OsLab`] (fresh catalog, fresh `TempDir`,
//! fresh real `IndexEngine`, ephemeral loopback port) and no `#[ignore]`. Each
//! assertion reads the contract value, never a weaker proxy.

#![cfg(feature = "opensearch")]

mod support;

use serde_json::{json, Map, Value};
use spacestorage_search::store::ShardManifestState;

use support::os_live::{encode_request, gzip, chunked, OsLab, Reply};

// ---------------------------------------------------------------------------
// Helpers
// ---------------------------------------------------------------------------

async fn create(lab: &OsLab, index: &str, body: Value) -> Reply {
    lab.json("PUT", &format!("/{index}"), &body).await
}

async fn create_plain(lab: &OsLab, index: &str) -> Reply {
    lab.request("PUT", &format!("/{index}")).await
}

fn mapping(properties: Value) -> Value {
    json!({ "settings": { "number_of_replicas": 0 }, "mappings": { "properties": properties } })
}

async fn put_doc(lab: &OsLab, index: &str, id: &str, body: Value, refresh: bool) -> Reply {
    let path = if refresh {
        format!("/{index}/_doc/{id}?refresh=true")
    } else {
        format!("/{index}/_doc/{id}")
    };
    lab.json("PUT", &path, &body).await
}

async fn search(lab: &OsLab, index: &str, body: Value) -> Reply {
    lab.json("POST", &format!("/{index}/_search"), &body).await
}

fn total(reply: &Reply) -> u64 {
    reply.json()["hits"]["total"]["value"]
        .as_u64()
        .unwrap_or_else(|| panic!("hits.total.value missing: {}", reply.text()))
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

async fn index_n(lab: &OsLab, index: &str) {
    for n in 1..=5 {
        let reply = put_doc(lab, index, &n.to_string(), json!({ "n": n }), true).await;
        assert_eq!(reply.status, 201, "seed doc {n}: {}", reply.text());
    }
}

// ---------------------------------------------------------------------------
// §1 / §7 — HTTP surface and version shim
// ---------------------------------------------------------------------------

#[tokio::test]
async fn os_http_root_info_band() {
    let lab = OsLab::boot().await;
    let reply = lab.request("GET", "/").await;
    assert_eq!(reply.status, 200, "{}", reply.text());
    let body = reply.json();
    let band = lab.engine.version_band();

    assert_eq!(body["version"]["distribution"], "opensearch");
    assert_eq!(body["version"]["number"], band.number);
    assert_eq!(body["version"]["build_flavor"], band.build_flavor);
    // §7: a Lucene version is neither required nor invented.
    assert!(body["version"].get("lucene_version").is_none(), "{body}");
    assert_eq!(body["tagline"], "You Know, for Search");
    assert!(!body["name"].as_str().unwrap_or_default().is_empty());
    assert_eq!(body["name"], "os-live");
    assert!(!body["cluster_name"].as_str().unwrap_or_default().is_empty());

    // A real UUID, never the literal "demo".
    let uuid = body["cluster_uuid"].as_str().expect("cluster_uuid");
    assert_ne!(uuid, "demo");
    uuid::Uuid::parse_str(uuid).expect("cluster_uuid is a UUID");
    assert_eq!(uuid, lab.engine.cluster_uuid().to_string());
}

#[tokio::test]
async fn os_http_head_matches_get() {
    let lab = OsLab::boot().await;
    let get = lab.request("GET", "/").await;
    assert_eq!(get.status, 200);

    let mut client = lab.client().await;
    client.write(&encode_request("HEAD", "/", &[], &[])).await;
    let head = client.read_head().await;
    let leftover = client.drain_to_eof().await;

    assert_eq!(head.status, get.status);
    assert_eq!(head.reason, get.reason);
    assert_eq!(head.header("content-type"), get.header("content-type"));
    assert_eq!(head.header("content-length"), get.header("content-length"));
    assert_eq!(head.header("x-elastic-product"), Some("Elasticsearch"));
    assert!(leftover.is_empty(), "HEAD wrote a body");
}

#[tokio::test]
async fn os_http_chunked_bulk() {
    let lab = OsLab::boot().await;
    let create = create_plain(&lab, "chunked").await;
    assert_eq!(create.status, 200);

    let ndjson = "{\"index\":{\"_id\":\"c1\"}}\n{\"title\":\"chunk\"}\n\
                  {\"index\":{\"_id\":\"c2\"}}\n{\"title\":\"two\"}\n";
    let framed = chunked(ndjson.as_bytes());
    let reply = lab
        .request_with(
            "POST",
            "/chunked/_bulk?refresh=true",
            &[
                ("Content-Type", "application/x-ndjson"),
                ("Transfer-Encoding", "chunked"),
            ],
            &framed,
        )
        .await;
    assert_eq!(reply.status, 200, "{}", reply.text());
    let body = reply.json();
    assert_eq!(body["errors"], false);
    let items = body["items"].as_array().expect("items");
    assert_eq!(items.len(), 2);
    assert_eq!(items[0]["index"]["_id"], "c1");
    assert_eq!(items[1]["index"]["_id"], "c2");
}

#[tokio::test]
async fn os_http_gzip_request() {
    let lab = OsLab::boot().await;
    let create = create_plain(&lab, "zipped").await;
    assert_eq!(create.status, 200);

    let ndjson = b"{\"index\":{\"_id\":\"gz\"}}\n{\"title\":\"gzip\"}\n";
    let compressed = gzip(ndjson);
    let reply = lab
        .request_with(
            "POST",
            "/zipped/_bulk?refresh=true",
            &[
                ("Content-Type", "application/x-ndjson"),
                ("Content-Encoding", "gzip"),
            ],
            &compressed,
        )
        .await;
    assert_eq!(reply.status, 200, "{}", reply.text());
    assert_eq!(reply.json()["errors"], false);

    let doc = lab.request("GET", "/zipped/_doc/gz").await;
    assert_eq!(doc.status, 200);
    assert_eq!(doc.json()["_source"]["title"], "gzip");
}

#[tokio::test]
async fn os_http_gzip_response() {
    let lab = OsLab::boot().await;
    let mut properties = Map::new();
    for field in 0..80 {
        properties.insert(format!("field_{field}"), json!({ "type": "keyword" }));
    }
    let reply = create(&lab, "big", json!({ "mappings": { "properties": properties } })).await;
    assert_eq!(reply.status, 200, "{}", reply.text());

    let reply = lab
        .request_with("GET", "/big", &[("Accept-Encoding", "gzip")], &[])
        .await;
    assert_eq!(reply.status, 200);
    assert!(reply.is_gzip(), "Content-Encoding: gzip missing");
    assert_eq!(reply.header("vary"), Some("Accept-Encoding"));
    let body = reply.json();
    assert_eq!(body["mappings"]["properties"].as_object().unwrap().len(), 80);
}

#[tokio::test]
async fn os_http_expect_100_continue() {
    let lab = OsLab::boot().await;
    let create = create_plain(&lab, "expect").await;
    assert_eq!(create.status, 200);

    let body = "{\"index\":{\"_id\":\"e1\"}}\n{\"title\":\"continue\"}\n";
    let length = body.len().to_string();
    let mut client = lab.client().await;
    client
        .write(&encode_request(
            "POST",
            "/expect/_bulk?refresh=true",
            &[
                ("Content-Type", "application/x-ndjson"),
                ("Expect", "100-continue"),
                ("Content-Length", length.as_str()),
            ],
            &[],
        ))
        .await;

    let interim = client.read_head().await;
    assert_eq!(interim.status, 100, "no interim 100 Continue");
    assert_eq!(interim.reason, "Continue");

    client.write(body.as_bytes()).await;
    let reply = client.read_reply().await;
    assert_eq!(reply.status, 200, "{}", reply.text());
    assert_eq!(reply.json()["errors"], false);
}

#[tokio::test]
async fn os_http_pipelining_order() {
    let lab = OsLab::boot().await;
    let mut client = lab.client().await;
    let first = encode_request("GET", "/", &[("Connection", "keep-alive")], &[]);
    let second = encode_request("GET", "/_cat", &[("Connection", "close")], &[]);
    client.write(&[first, second].concat()).await;

    let one = client.read_reply().await;
    let two = client.read_reply().await;
    assert_eq!(one.status, 200);
    assert!(one.json().get("cluster_uuid").is_some(), "{}", one.text());
    assert!(!one.text().contains("/_cat/indices"), "{}", one.text());
    assert_eq!(two.status, 200);
    assert!(two.text().contains("/_cat/indices"), "{}", two.text());
}

#[tokio::test]
async fn os_http_method_not_allowed_allow() {
    let lab = OsLab::boot().await;
    let reply = lab.request("DELETE", "/").await;
    assert_eq!(reply.status, 405);
    assert_eq!(reply.reason, "Method Not Allowed");
    assert_eq!(reply.header("allow"), Some("GET, HEAD"));
    assert_eq!(reply.error_type(), "method_not_allowed");
}

#[tokio::test]
async fn os_http_unsupported_media_type() {
    let lab = OsLab::boot().await;
    let reply = lab
        .request_with(
            "POST",
            "/_bulk",
            &[("Content-Type", "text/plain")],
            b"{}",
        )
        .await;
    assert_eq!(reply.status, 415);
    assert_eq!(reply.reason, "Unsupported Media Type");
    assert_eq!(reply.error_type(), "unsupported_media_type");
    let reason = reply.error_reason();
    assert!(reason.contains("application/json"), "{reason}");
    assert!(reason.contains("application/x-ndjson"), "{reason}");
}

#[tokio::test]
async fn os_http_body_too_large() {
    let lab = OsLab::boot().await;
    let request = format!(
        "POST /_bulk HTTP/1.1\r\nHost: 127.0.0.1\r\nAuthorization: {}\r\n\
         Content-Length: 16777217\r\nConnection: close\r\n\r\n",
        support::os_live::AUTH
    );
    let reply = lab.raw(request.as_bytes()).await;
    assert_eq!(reply.status, 413);
    assert_eq!(reply.reason, "Payload Too Large");
    assert_eq!(reply.error_type(), "content_too_long");
}

#[tokio::test]
async fn os_http_error_reason_phrase() {
    // One principal slot, so a second live connection is a real 429 (§1.5).
    let lab = OsLab::boot_with_limits(Some(spacestorage_compat::Limits {
        max_connections_per_principal: 1,
        ..Default::default()
    }))
    .await;

    let mut holder = lab.client().await;
    holder
        .write(&encode_request("GET", "/", &[("Connection", "keep-alive")], &[]))
        .await;
    let first = holder.read_reply().await;
    assert_eq!(first.status, 200, "{}", first.text());

    let reply = lab.request("GET", "/").await;
    assert_eq!(reply.status, 429);
    assert_eq!(reply.reason, "Too Many Requests");
    assert_ne!(reply.reason, "Error");
    assert_eq!(reply.error_type(), "es_rejected_execution_exception");
    assert!(reply.header("retry-after").is_some(), "{:?}", reply.headers);
    drop(holder);
}

#[tokio::test]
async fn os_http_filter_path() {
    let lab = OsLab::boot().await;
    let reply = lab.request("GET", "/?filter_path=version.number").await;
    assert_eq!(reply.status, 200);
    let body = reply.json();
    let number = lab.engine.version_band().number.clone();
    assert_eq!(body, json!({ "version": { "number": number } }), "{body}");
}

// ---------------------------------------------------------------------------
// §2 — index lifecycle and metadata
// ---------------------------------------------------------------------------

#[tokio::test]
async fn os_index_create_get_delete() {
    let lab = OsLab::boot().await;
    let created = create(
        &lab,
        "products",
        json!({
            "settings": { "number_of_replicas": 0 },
            "mappings": { "properties": { "sku": { "type": "keyword" } } }
        }),
    )
    .await;
    assert_eq!(created.status, 200, "{}", created.text());
    assert_eq!(created.json()["acknowledged"], true);
    assert_eq!(created.json()["index"], "products");

    let got = lab.request("GET", "/products").await;
    assert_eq!(got.status, 200);
    let body = got.json();
    assert_eq!(body["mappings"]["properties"]["sku"]["type"], "keyword");
    assert_eq!(body["settings"]["index"]["number_of_replicas"], 0);
    assert!(body.get("aliases").is_some());

    let deleted = lab.request("DELETE", "/products").await;
    assert_eq!(deleted.status, 200);
    assert_eq!(deleted.json()["acknowledged"], true);

    let missing = lab.request("GET", "/products").await;
    assert_eq!(missing.status, 404);
    assert_eq!(missing.error_type(), "index_not_found_exception");
}

#[tokio::test]
async fn os_index_create_conflict() {
    let lab = OsLab::boot().await;
    assert_eq!(create_plain(&lab, "dup").await.status, 200);
    let reply = create_plain(&lab, "dup").await;
    assert_eq!(reply.status, 409, "{}", reply.text());
    assert_eq!(reply.error_type(), "resource_already_exists_exception");
}

#[tokio::test]
async fn os_index_shards_refused() {
    let lab = OsLab::boot().await;
    let reply = create(
        &lab,
        "wide",
        json!({ "settings": { "number_of_shards": 5 } }),
    )
    .await;
    assert_eq!(reply.status, 400);
    assert_eq!(reply.error_type(), "illegal_argument_exception");
    let reason = reply.error_reason();
    assert!(reason.contains("[number_of_shards] is [5]"), "{reason}");
    assert_eq!(lab.request("GET", "/wide").await.status, 404);
}

#[tokio::test]
async fn os_index_metadata_restart() {
    let mut lab = OsLab::boot().await;
    let body = json!({
        "settings": { "number_of_replicas": 0, "refresh_interval": "2s" },
        "mappings": {
            "properties": {
                "sku": { "type": "keyword" },
                "title": { "type": "text" }
            }
        },
        "aliases": { "current": {} }
    });
    assert_eq!(create(&lab, "catalog", body).await.status, 200);

    let before = lab.request("GET", "/catalog").await.json();
    assert_eq!(before["mappings"]["properties"]["sku"]["type"], "keyword");
    assert!(before["aliases"].get("current").is_some());
    assert_eq!(before["settings"]["index"]["refresh_interval"], "2000ms");

    lab.restart().await;

    let after = lab.request("GET", "/catalog").await.json();
    assert_eq!(after, before, "metadata changed across a restart");
}

#[tokio::test]
async fn os_mapping_additive_update() {
    let lab = OsLab::boot().await;
    assert_eq!(
        create(&lab, "mapped", mapping(json!({ "a": { "type": "keyword" } })))
            .await
            .status,
        200
    );

    let added = lab
        .json(
            "PUT",
            "/mapped/_mapping",
            &json!({ "properties": { "b": { "type": "keyword" } } }),
        )
        .await;
    assert_eq!(added.status, 200, "{}", added.text());
    assert_eq!(added.json()["acknowledged"], true);

    let got = lab.request("GET", "/mapped/_mapping").await.json();
    assert_eq!(got["mapped"]["mappings"]["properties"]["a"]["type"], "keyword");
    assert_eq!(got["mapped"]["mappings"]["properties"]["b"]["type"], "keyword");

    let conflict = lab
        .json(
            "PUT",
            "/mapped/_mapping",
            &json!({ "properties": { "a": { "type": "integer" } } }),
        )
        .await;
    assert_eq!(conflict.status, 400);
    assert_eq!(conflict.error_type(), "illegal_argument_exception");
    assert!(
        conflict.error_reason().contains("mapping conflict on field [a]"),
        "{}",
        conflict.error_reason()
    );
}

#[tokio::test]
async fn os_mapping_field_get() {
    let lab = OsLab::boot().await;
    assert_eq!(
        create(&lab, "fields", mapping(json!({ "sku": { "type": "keyword" } })))
            .await
            .status,
        200
    );

    let got = lab.request("GET", "/fields/_mapping/field/sku").await;
    assert_eq!(got.status, 200);
    assert_eq!(
        got.json()["fields"]["mappings"]["sku"]["type"],
        "keyword"
    );

    let missing = lab.request("GET", "/fields/_mapping/field/absent").await;
    assert_eq!(missing.status, 404);
    assert_eq!(missing.error_type(), "index_not_found_exception");
    assert!(missing.error_reason().contains("absent"), "{}", missing.error_reason());
}

// ---------------------------------------------------------------------------
// §2 — document CRUD
// ---------------------------------------------------------------------------

#[tokio::test]
async fn os_doc_index_get_delete() {
    let lab = OsLab::boot().await;
    assert_eq!(create_plain(&lab, "docs").await.status, 200);

    let index = put_doc(&lab, "docs", "1", json!({ "title": "hello", "n": 1 }), true).await;
    assert_eq!(index.status, 201, "{}", index.text());
    let body = index.json();
    assert_eq!(body["result"], "created");
    assert_eq!(body["_version"], 1);
    assert_eq!(body["_seq_no"], 0);
    assert_eq!(body["_primary_term"], 1);

    let got = lab.request("GET", "/docs/_doc/1").await;
    assert_eq!(got.status, 200);
    let body = got.json();
    assert_eq!(body["found"], true);
    assert_eq!(body["_source"], json!({ "title": "hello", "n": 1 }));
    assert_eq!(body["_version"], 1);
    assert_eq!(body["_seq_no"], 0);
    assert_eq!(body["_primary_term"], 1);

    let deleted = lab.request("DELETE", "/docs/_doc/1").await;
    assert_eq!(deleted.status, 200);
    assert_eq!(deleted.json()["result"], "deleted");

    let gone = lab.request("GET", "/docs/_doc/1").await;
    assert_eq!(gone.status, 404);
    assert_eq!(gone.json()["found"], false);
}

#[tokio::test]
async fn os_doc_create_conflict() {
    let lab = OsLab::boot().await;
    assert_eq!(create_plain(&lab, "create").await.status, 200);

    let first = lab
        .json("PUT", "/create/_create/1", &json!({ "v": "first" }))
        .await;
    assert_eq!(first.status, 201, "{}", first.text());

    let second = lab
        .json("PUT", "/create/_create/1", &json!({ "v": "second" }))
        .await;
    assert_eq!(second.status, 409, "{}", second.text());
    assert_eq!(second.error_type(), "version_conflict_engine_exception");

    let got = lab.request("GET", "/create/_doc/1").await.json();
    assert_eq!(got["_source"], json!({ "v": "first" }), "conflict mutated the doc");
    assert_eq!(got["_version"], 1);
}

#[tokio::test]
async fn os_doc_create_only() {
    let lab = OsLab::boot().await;
    assert_eq!(create_plain(&lab, "createonly").await.status, 200);

    let created = lab
        .json("PUT", "/createonly/_create/free", &json!({ "v": 1 }))
        .await;
    assert_eq!(created.status, 201, "{}", created.text());
    assert_eq!(created.json()["result"], "created");
    assert_eq!(created.json()["_version"], 1);

    // The ordinary `_doc` route is the update path; `_create` itself never
    // updates an existing id (covered by `os_doc_create_conflict`).
    let updated = lab
        .json("PUT", "/createonly/_doc/free", &json!({ "v": 2 }))
        .await;
    assert_eq!(updated.status, 200);
    assert_eq!(updated.json()["result"], "updated");
    assert_eq!(updated.json()["_version"], 2);
}

#[tokio::test]
async fn os_doc_auto_id_unique() {
    let lab = OsLab::boot().await;
    assert_eq!(create_plain(&lab, "auto").await.status, 200);

    let one = lab.json("POST", "/auto/_doc?refresh=true", &json!({ "n": 1 })).await;
    let two = lab.json("POST", "/auto/_doc?refresh=true", &json!({ "n": 2 })).await;
    assert_eq!(one.status, 201, "{}", one.text());
    assert_eq!(two.status, 201, "{}", two.text());
    let first = one.json()["_id"].as_str().expect("_id").to_string();
    let second = two.json()["_id"].as_str().expect("_id").to_string();
    assert!(!first.is_empty());
    assert_ne!(first, second);
    assert_eq!(lab.request("GET", &format!("/auto/_doc/{first}")).await.status, 200);
    assert_eq!(lab.request("GET", &format!("/auto/_doc/{second}")).await.status, 200);
}

#[tokio::test]
async fn os_doc_version_external_conflict() {
    let lab = OsLab::boot().await;
    assert_eq!(create_plain(&lab, "versioned").await.status, 200);

    let created = lab
        .json(
            "PUT",
            "/versioned/_doc/1?version=5&version_type=external",
            &json!({ "v": "five" }),
        )
        .await;
    assert_eq!(created.status, 201, "{}", created.text());
    assert_eq!(created.json()["_version"], 5);

    for requested in [4, 5] {
        let conflict = lab
            .json(
                "PUT",
                &format!("/versioned/_doc/1?version={requested}&version_type=external"),
                &json!({ "v": "stale" }),
            )
            .await;
        assert_eq!(conflict.status, 409, "version {requested}: {}", conflict.text());
        assert_eq!(conflict.error_type(), "version_conflict_engine_exception");
        let got = lab.request("GET", "/versioned/_doc/1").await.json();
        assert_eq!(got["_source"], json!({ "v": "five" }), "conflict mutated the doc");
        assert_eq!(got["_version"], 5);
    }

    let advanced = lab
        .json(
            "PUT",
            "/versioned/_doc/1?version=6&version_type=external",
            &json!({ "v": "six" }),
        )
        .await;
    assert_eq!(advanced.status, 200, "{}", advanced.text());
    assert_eq!(advanced.json()["_version"], 6);

    // `external_gte` accepts the same version; `external` above refused it.
    let same = lab
        .json(
            "PUT",
            "/versioned/_doc/1?version=6&version_type=external_gte",
            &json!({ "v": "gte" }),
        )
        .await;
    assert_eq!(same.status, 200, "{}", same.text());
    assert_eq!(same.json()["_version"], 6);
    assert_eq!(
        lab.request("GET", "/versioned/_doc/1").await.json()["_source"],
        json!({ "v": "gte" })
    );
}

#[tokio::test]
async fn os_mget_per_doc_found() {
    let lab = OsLab::boot().await;
    assert_eq!(create_plain(&lab, "mget").await.status, 200);
    assert_eq!(put_doc(&lab, "mget", "1", json!({ "v": 1 }), true).await.status, 201);
    assert_eq!(put_doc(&lab, "mget", "2", json!({ "v": 2 }), true).await.status, 201);

    let reply = lab
        .json("POST", "/mget/_mget", &json!({ "ids": ["2", "absent", "1"] }))
        .await;
    assert_eq!(reply.status, 200, "{}", reply.text());
    let docs = reply.json()["docs"].as_array().expect("docs").clone();
    assert_eq!(docs.len(), 3);
    assert_eq!(docs[0]["_id"], "2");
    assert_eq!(docs[0]["found"], true);
    assert_eq!(docs[0]["_source"], json!({ "v": 2 }));
    assert_eq!(docs[1]["_id"], "absent");
    assert_eq!(docs[1]["found"], false);
    assert_eq!(docs[2]["_id"], "1");
    assert_eq!(docs[2]["found"], true);
    assert_eq!(docs[2]["_source"], json!({ "v": 1 }));
}

#[tokio::test]
async fn os_bulk_per_item_status() {
    let lab = OsLab::boot().await;
    assert_eq!(create_plain(&lab, "bulk").await.status, 200);

    let ndjson = "{\"index\":{\"_id\":\"1\"}}\n{\"n\":1}\n\
                  {\"create\":{\"_id\":\"1\"}}\n{\"n\":2}\n\
                  {\"index\":{\"_id\":\"2\"}}\n{\"n\":3}\n";
    let reply = lab.ndjson("/bulk/_bulk?refresh=true", ndjson).await;
    assert_eq!(reply.status, 200, "{}", reply.text());
    let body = reply.json();
    assert_eq!(body["errors"], true);
    let items = body["items"].as_array().expect("items");
    assert_eq!(items.len(), 3);
    assert_eq!(items[0]["index"]["_id"], "1");
    assert_eq!(items[0]["index"]["status"], 201);
    assert_eq!(items[0]["index"]["result"], "created");
    assert_eq!(items[1]["create"]["_id"], "1");
    assert_eq!(items[1]["create"]["status"], 409);
    assert_eq!(
        items[1]["create"]["error"]["type"],
        "version_conflict_engine_exception"
    );
    assert_eq!(items[2]["index"]["_id"], "2");
    assert_eq!(items[2]["index"]["status"], 201);
}

// ---------------------------------------------------------------------------
// §3 — the search subset
// ---------------------------------------------------------------------------

#[tokio::test]
async fn os_search_match_all_from_size() {
    let lab = OsLab::boot().await;
    assert_eq!(create_plain(&lab, "pages").await.status, 200);
    index_n(&lab, "pages").await;

    let reply = search(
        &lab,
        "pages",
        json!({
            "query": { "match_all": {} },
            "from": 1,
            "size": 2,
            "sort": [{ "n": { "order": "asc" } }]
        }),
    )
    .await;
    assert_eq!(reply.status, 200, "{}", reply.text());
    assert_eq!(total(&reply), 5);
    assert_eq!(ids(&reply), vec!["2", "3"]);
    let body = reply.json();
    assert_eq!(body["_shards"]["total"], 1);
    assert_eq!(body["_shards"]["successful"], 1);
    assert_eq!(body["_shards"]["failed"], 0);
    assert_eq!(body["timed_out"], false);
}

#[tokio::test]
async fn os_search_term_keyword() {
    let lab = OsLab::boot().await;
    assert_eq!(
        create(
            &lab,
            "term",
            mapping(json!({
                "status": { "type": "keyword" },
                "n": { "type": "integer" }
            }))
        )
        .await
        .status,
        200
    );
    assert_eq!(
        put_doc(&lab, "term", "1", json!({ "status": "open", "n": 1 }), true)
            .await
            .status,
        201
    );
    assert_eq!(
        put_doc(&lab, "term", "2", json!({ "status": "closed", "n": 2 }), true)
            .await
            .status,
        201
    );

    let reply = search(&lab, "term", json!({ "query": { "term": { "status": "open" } } })).await;
    assert_eq!(reply.status, 200, "{}", reply.text());
    assert_eq!(total(&reply), 1);
    assert_eq!(ids(&reply), vec!["1"]);
}

#[tokio::test]
async fn os_search_match_phrase() {
    let lab = OsLab::boot().await;
    assert_eq!(
        create(
            &lab,
            "phrase",
            mapping(json!({ "title": { "type": "text" } }))
        )
        .await
        .status,
        200
    );
    assert_eq!(
        put_doc(&lab, "phrase", "1", json!({ "title": "quick brown fox" }), true)
            .await
            .status,
        201
    );
    assert_eq!(
        put_doc(&lab, "phrase", "2", json!({ "title": "slow turtle" }), true)
            .await
            .status,
        201
    );

    let exact = search(
        &lab,
        "phrase",
        json!({ "query": { "match_phrase": { "title": { "query": "quick fox", "slop": 0 } } } }),
    )
    .await;
    assert_eq!(exact.status, 200, "{}", exact.text());
    assert_eq!(total(&exact), 0, "slop 0 must not bridge a gap");

    let slop = search(
        &lab,
        "phrase",
        json!({ "query": { "match_phrase": { "title": { "query": "quick fox", "slop": 1 } } } }),
    )
    .await;
    assert_eq!(slop.status, 200, "{}", slop.text());
    assert_eq!(total(&slop), 1);
    assert_eq!(ids(&slop), vec!["1"]);
}

#[tokio::test]
async fn os_search_constant_score() {
    let lab = OsLab::boot().await;
    assert_eq!(
        create(
            &lab,
            "scored",
            mapping(json!({ "status": { "type": "keyword" } }))
        )
        .await
        .status,
        200
    );
    assert_eq!(
        put_doc(&lab, "scored", "1", json!({ "status": "open" }), true)
            .await
            .status,
        201
    );

    let reply = search(
        &lab,
        "scored",
        json!({
            "query": {
                "constant_score": {
                    "filter": { "term": { "status": "open" } },
                    "boost": 3.0
                }
            }
        }),
    )
    .await;
    assert_eq!(reply.status, 200, "{}", reply.text());
    assert_eq!(total(&reply), 1);
    let hit = &hits(&reply)[0];
    assert_eq!(hit["_score"], 3.0, "constant_score score must equal the boost");
}

#[tokio::test]
async fn os_search_bool_must_filter() {
    let lab = OsLab::boot().await;
    assert_eq!(
        create(
            &lab,
            "comp",
            mapping(json!({
                "status": { "type": "keyword" },
                "n": { "type": "integer" }
            }))
        )
        .await
        .status,
        200
    );
    for (id, status, n) in [("1", "open", 1), ("2", "open", 3), ("3", "closed", 4)] {
        assert_eq!(
            put_doc(
                &lab,
                "comp",
                id,
                json!({ "status": status, "n": n }),
                true
            )
            .await
            .status,
            201
        );
    }

    let reply = search(
        &lab,
        "comp",
        json!({
            "query": {
                "bool": {
                    "must": [{ "range": { "n": { "gte": 2 } } }],
                    "filter": [{ "term": { "status": "open" } }]
                }
            }
        }),
    )
    .await;
    assert_eq!(reply.status, 200, "{}", reply.text());
    assert_eq!(total(&reply), 1);
    assert_eq!(ids(&reply), vec!["2"]);
}

#[tokio::test]
async fn os_search_range_date() {
    let lab = OsLab::boot().await;
    assert_eq!(
        create(
            &lab,
            "dated",
            mapping(json!({ "when": { "type": "date" } }))
        )
        .await
        .status,
        200
    );
    for (id, when) in [
        ("1", "2024-01-01"),
        ("2", "2024-06-01"),
        ("3", "2025-01-01"),
    ] {
        assert_eq!(
            put_doc(&lab, "dated", id, json!({ "when": when }), true)
                .await
                .status,
            201
        );
    }

    // 2024-01-01T00:00:00Z <= when < 2025-01-01T00:00:00Z.
    let reply = search(
        &lab,
        "dated",
        json!({
            "query": {
                "range": {
                    "when": {
                        "gte": 1_704_067_200_000u64,
                        "lt": 1_735_689_600_000u64
                    }
                }
            }
        }),
    )
    .await;
    assert_eq!(reply.status, 200, "{}", reply.text());
    assert_eq!(total(&reply), 2);
    assert_eq!(sorted_ids(&reply), vec!["1", "2"]);
}

#[tokio::test]
async fn os_search_unknown_clause_pointer() {
    let lab = OsLab::boot().await;
    assert_eq!(create_plain(&lab, "unknown").await.status, 200);
    let reply = search(
        &lab,
        "unknown",
        // `fuzzy` is a real node since Increment 2 (`T080`); the probe names a
        // clause outside every increment's set to keep the assertion strength.
        json!({ "query": { "unlisted": { "title": "x" } } }),
    )
    .await;
    assert_eq!(reply.status, 400, "{}", reply.text());
    assert_eq!(reply.error_type(), "parsing_exception");
    assert_eq!(
        reply.error_reason(),
        "unknown query [unlisted] at /query/unlisted"
    );
    let body = reply.json();
    let root = body["error"]["root_cause"].as_array().expect("root_cause");
    assert_eq!(root[0]["type"], "parsing_exception");
}

#[tokio::test]
async fn os_search_refresh_visibility() {
    let lab = OsLab::boot().await;
    assert_eq!(create_plain(&lab, "vis").await.status, 200);

    assert_eq!(
        put_doc(&lab, "vis", "1", json!({ "title": "hidden" }), false)
            .await
            .status,
        201
    );
    let before = search(&lab, "vis", json!({ "query": { "match_all": {} } })).await;
    assert_eq!(before.status, 200, "{}", before.text());
    assert_eq!(total(&before), 0, "a search must not refresh on its own");

    let refreshed = lab.request("POST", "/vis/_refresh").await;
    assert_eq!(refreshed.status, 200, "{}", refreshed.text());
    assert_eq!(refreshed.json()["_shards"]["successful"], 1);

    let after = search(&lab, "vis", json!({ "query": { "match_all": {} } })).await;
    assert_eq!(after.status, 200, "{}", after.text());
    assert_eq!(total(&after), 1);
    assert_eq!(ids(&after), vec!["1"]);
}

// ---------------------------------------------------------------------------
// §2 / §5 — `_cat`, health, by-query, unsupported probe
// ---------------------------------------------------------------------------

#[tokio::test]
async fn os_cat_indices_real_counts() {
    let lab = OsLab::boot().await;
    assert_eq!(create_plain(&lab, "counted").await.status, 200);
    for id in ["1", "2", "3"] {
        assert_eq!(
            put_doc(&lab, "counted", id, json!({ "n": 1 }), true)
                .await
                .status,
            201
        );
    }
    let deleted = lab.request("DELETE", "/counted/_doc/3?refresh=true").await;
    assert_eq!(deleted.status, 200);

    let reply = lab.request("GET", "/_cat/indices?format=json").await;
    assert_eq!(reply.status, 200, "{}", reply.text());
    let rows = reply.json();
    let row = rows
        .as_array()
        .expect("rows")
        .iter()
        .find(|row| row["index"] == "counted")
        .expect("counted row");
    assert_eq!(row["health"], "green");
    assert_eq!(row["status"], "open");
    assert_eq!(row["docs.count"], 2);
    assert_eq!(row["pri"], 1);
    assert_eq!(row["rep"], 0);

    let text = lab
        .request("GET", "/_cat/indices/counted?h=docs.count&format=text")
        .await;
    assert_eq!(text.status, 200);
    assert_eq!(text.text(), "2\n");
}

#[tokio::test]
async fn os_cluster_health_computed() {
    let mut lab = OsLab::boot().await;
    assert_eq!(create_plain(&lab, "green_idx").await.status, 200);
    let yellow = create(
        &lab,
        "yellow_idx",
        json!({ "settings": { "number_of_replicas": 1 } }),
    )
    .await;
    assert_eq!(yellow.status, 200, "{}", yellow.text());
    assert_eq!(create_plain(&lab, "red_idx").await.status, 200);

    // Force the durable shard row to `Red` (empty index: a restart's refresh
    // early-returns, so the state survives instead of being promoted).
    lab.force_shard_state("red_idx", ShardManifestState::Red);
    lab.restart().await;

    let green = lab.request("GET", "/_cluster/health/green_idx").await;
    assert_eq!(green.status, 200);
    assert_eq!(green.json()["status"], "green");
    assert_eq!(green.json()["unassigned_shards"], 0);

    let yellow = lab.request("GET", "/_cluster/health/yellow_idx").await;
    assert_eq!(yellow.status, 200);
    assert_eq!(yellow.json()["status"], "yellow");
    assert_eq!(yellow.json()["number_of_replicas"], 1);
    assert_eq!(yellow.json()["unassigned_shards"], 1);
    assert_eq!(yellow.json()["active_primary_shards"], 1);

    let red = lab.request("GET", "/_cluster/health/red_idx").await;
    assert_eq!(red.status, 200);
    assert_eq!(red.json()["status"], "red");
    assert_eq!(red.json()["active_primary_shards"], 0);
    assert_eq!(red.json()["active_shards"], 0);
    assert_eq!(red.json()["unassigned_shards"], 1);

    let cluster = lab.request("GET", "/_cluster/health").await;
    assert_eq!(cluster.status, 200);
    assert_eq!(cluster.json()["status"], "red", "{}", cluster.text());

    let per_index = lab.request("GET", "/_cluster/health?level=indices").await;
    assert_eq!(per_index.status, 200);
    assert_eq!(per_index.json()["indices"]["green_idx"], "green");
    assert_eq!(per_index.json()["indices"]["yellow_idx"], "yellow");
    assert_eq!(per_index.json()["indices"]["red_idx"], "red");

    let cat = lab.request("GET", "/_cat/indices?format=json").await;
    let rows = cat.json();
    let red_row = rows
        .as_array()
        .unwrap()
        .iter()
        .find(|row| row["index"] == "red_idx")
        .expect("red row");
    assert_eq!(red_row["health"], "red");
}

#[tokio::test]
async fn os_delete_by_query_params() {
    let lab = OsLab::boot().await;
    assert_eq!(
        create(
            &lab,
            "byq",
            mapping(json!({ "n": { "type": "integer" } }))
        )
        .await
        .status,
        200
    );
    for n in 1..=3 {
        assert_eq!(
            put_doc(&lab, "byq", &n.to_string(), json!({ "n": n }), true)
                .await
                .status,
            201
        );
    }

    // `max_docs` caps the deleted count.
    let capped = lab
        .json(
            "POST",
            "/byq/_delete_by_query?refresh=true",
            &json!({ "query": { "range": { "n": { "gte": 0 } } }, "max_docs": 1 }),
        )
        .await;
    assert_eq!(capped.status, 200, "{}", capped.text());
    let body = capped.json();
    assert_eq!(body["deleted"], 1);
    assert_eq!(body["version_conflicts"], 0);
    assert_eq!(body["timed_out"], false);
    assert!(body["failures"].as_array().unwrap().is_empty());

    // `conflicts=proceed` is honoured on the remaining documents.
    let proceeded = lab
        .json(
            "POST",
            "/byq/_delete_by_query?refresh=true&conflicts=proceed",
            &json!({ "query": { "range": { "n": { "gte": 0 } } } }),
        )
        .await;
    assert_eq!(proceeded.status, 200, "{}", proceeded.text());
    assert_eq!(proceeded.json()["deleted"], 2);
    assert_eq!(proceeded.json()["version_conflicts"], 0);
    assert_eq!(
        search(&lab, "byq", json!({ "query": { "match_all": {} } }))
            .await
            .json()["hits"]["total"]["value"],
        0
    );

    let script = lab
        .json(
            "POST",
            "/byq/_delete_by_query",
            &json!({
                "query": { "match_all": {} },
                "script": { "source": "ctx._source.x = 1" }
            }),
        )
        .await;
    assert_eq!(script.status, 400, "{}", script.text());
    assert_eq!(script.error_type(), "unsupported_operation");
    assert!(script.error_reason().contains("[script]"), "{}", script.error_reason());

    let slices = lab
        .json(
            "POST",
            "/byq/_delete_by_query",
            &json!({ "query": { "match_all": {} }, "slices": 2 }),
        )
        .await;
    assert_eq!(slices.status, 400, "{}", slices.text());
    assert_eq!(slices.error_type(), "illegal_argument_exception");
    assert!(slices.error_reason().contains("[slices]"), "{}", slices.error_reason());
}

#[tokio::test]
async fn os_probe_field_caps() {
    let lab = OsLab::boot().await;
    let created = create(
        &lab,
        "caps",
        mapping(json!({
            "kind": { "type": "keyword" },
            "n": { "type": "long" },
            "body": { "type": "text" },
        })),
    )
    .await;
    assert_eq!(created.status, 200, "{}", created.text());

    let reply = lab.request("GET", "/caps/_field_caps").await;
    assert_eq!(reply.status, 200, "{}", reply.text());
    let fields = &reply.json()["fields"];
    assert_eq!(fields["kind"]["keyword"]["type"], "keyword");
    assert_eq!(fields["kind"]["keyword"]["searchable"], true);
    assert_eq!(fields["kind"]["keyword"]["aggregatable"], true);
    assert_eq!(fields["n"]["long"]["type"], "long");
    assert_eq!(fields["body"]["text"]["aggregatable"], false);

    let filtered = lab
        .json("POST", "/caps/_field_caps", &json!({ "fields": ["n"] }))
        .await;
    assert_eq!(filtered.status, 200, "{}", filtered.text());
    let fields = &filtered.json()["fields"];
    assert!(fields.get("n").is_some(), "{}", filtered.text());
    assert!(fields.get("kind").is_none(), "{}", filtered.text());

    let all = lab.request("GET", "/_field_caps").await;
    assert_eq!(all.status, 200, "{}", all.text());
    assert!(all.json()["fields"].get("kind").is_some(), "{}", all.text());
    assert_eq!(all.json()["indices"], json!(["caps"]));
}

/// Assert a route refusal: `400`, a named row, and the capability in the reason.
fn assert_route_refusal(reply: &Reply, row: &str, needle: &str) {
    assert_eq!(reply.status, 400, "{}", reply.text());
    assert_eq!(reply.error_type(), "unsupported_operation", "{}", reply.text());
    let reason = reply.error_reason();
    assert!(reason.contains(needle), "{needle} missing from {reason}");
    assert!(reason.contains(row), "{row} missing from {reason}");
}

#[tokio::test]
async fn os_index_template_api() {
    let lab = OsLab::boot().await;
    // The composable template surface is real (Phase 4): an unknown name is a
    // named 404, and a stored template is returned verbatim.
    let missing = lab.request("GET", "/_index_template/x").await;
    assert_eq!(missing.status, 404, "{}", missing.text());

    let stored = lab
        .json(
            "PUT",
            "/_index_template/x",
            &json!({"index_patterns": ["x-*"], "template": {"settings": {}}}),
        )
        .await;
    assert_eq!(stored.status, 200, "{}", stored.text());
    let read = lab.request("GET", "/_index_template/x").await;
    assert_eq!(read.status, 200, "{}", read.text());
    assert_eq!(read.json()["index_templates"][0]["name"], "x");
}

#[tokio::test]
async fn os_probe_mapping_type_depth() {
    let lab = OsLab::boot().await;
    // Each later-increment datatype is declared and validated, then refused by
    // name with the capability-matrix row that explains it.
    let cases = [
        ("half_float", json!({"type": "half_float"}), "OS-D4-004"),
        ("geo_point", json!({"type": "geo_point"}), "OS-D4-004"),
        ("rank_features", json!({"type": "rank_features"}), "OS-D4-004"),
        ("completion", json!({"type": "completion"}), "OS-D6-010"),
        ("histogram", json!({"type": "histogram"}), "OS-D7-001"),
    ];
    for (index, (ty, body, row)) in cases.into_iter().enumerate() {
        let reply = create(
            &lab,
            &format!("depth-{index}"),
            json!({ "mappings": { "properties": { "f": body } } }),
        )
        .await;
        assert_eq!(reply.status, 400, "{ty}: {}", reply.text());
        let reason = reply.error_reason();
        assert!(reason.contains(ty), "{ty}: {reason}");
        assert!(reason.contains(row), "{ty}: {reason}");
    }
}

#[tokio::test]
async fn os_probe_termvectors() {
    let lab = OsLab::boot().await;
    assert_route_refusal(
        &lab.request("GET", "/idx/_termvectors/1").await,
        "OS-D5-003",
        "GET /idx/_termvectors/1",
    );
}

#[tokio::test]
async fn os_probe_msearch() {
    let lab = OsLab::boot().await;
    assert_eq!(create_plain(&lab, "ms").await.status, 200);
    for (id, n) in [("1", 1), ("2", 2), ("3", 3)] {
        let reply = put_doc(&lab, "ms", id, json!({ "n": n }), true).await;
        assert_eq!(reply.status, 201, "{}", reply.text());
    }
    let body = concat!(
        "{\"index\":\"ms\"}\n",
        "{\"query\":{\"range\":{\"n\":{\"gte\":2}}},\"size\":1}\n",
        "{}\n",
        "{\"query\":{\"match_all\":{}},\"size\":0}\n",
    );
    let reply = lab.ndjson("/_msearch", body).await;
    assert_eq!(reply.status, 200, "{}", reply.text());
    let responses = reply.json()["responses"]
        .as_array()
        .expect("responses")
        .clone();
    assert_eq!(responses.len(), 2);
    assert_eq!(responses[0]["hits"]["total"]["value"], 2);
    assert_eq!(responses[1]["hits"]["total"]["value"], 3);

    // A per-request failure is its own `error`/`status`, not a failed envelope.
    let body = "{\"index\":\"missing\"}\n{\"query\":{\"match_all\":{}}}\n";
    let reply = lab.ndjson("/ms/_msearch", body).await;
    assert_eq!(reply.status, 200, "{}", reply.text());
    let responses = reply.json()["responses"].as_array().expect("responses").clone();
    assert_eq!(responses[0]["status"], 404);
    assert_eq!(
        responses[0]["error"]["type"],
        "index_not_found_exception"
    );
}

#[tokio::test]
async fn os_probe_msearch_template() {
    let lab = OsLab::boot().await;
    assert_route_refusal(
        &lab.request("POST", "/_msearch/template").await,
        "OS-D6-053",
        "POST /_msearch/template",
    );
}

#[tokio::test]
async fn os_pit_scroll_roundtrip() {
    let lab = OsLab::boot().await;
    assert_eq!(create_plain(&lab, "ps").await.status, 200);
    for (id, n) in [("1", 1), ("2", 2), ("3", 3)] {
        assert_eq!(
            put_doc(&lab, "ps", id, json!({ "n": n }), true).await.status,
            201
        );
    }

    // `POST /{index}/_search?scroll=1m` pins the generation and returns a page.
    let first = lab
        .json(
            "POST",
            "/ps/_search?scroll=1m",
            &json!({ "size": 2, "sort": [{ "n": "asc" }] }),
        )
        .await;
    assert_eq!(first.status, 200, "{}", first.text());
    let scroll_id = first.json()["_scroll_id"]
        .as_str()
        .expect("_scroll_id")
        .to_string();
    assert_eq!(first.json()["hits"]["total"]["value"], 3);
    assert_eq!(ids(&first), vec!["1".to_string(), "2".to_string()]);

    // The continuation returns the second page of the same ordered list.
    let second = lab
        .json(
            "POST",
            "/_search/scroll",
            &json!({ "scroll": "1m", "scroll_id": scroll_id }),
        )
        .await;
    assert_eq!(second.status, 200, "{}", second.text());
    assert_eq!(ids(&second), vec!["3".to_string()]);
    assert_eq!(second.json()["_scroll_id"].as_str(), Some(scroll_id.as_str()));

    // `DELETE /_search/scroll` releases the context for real.
    let cleared = lab
        .json(
            "DELETE",
            "/_search/scroll",
            &json!({ "scroll_id": [scroll_id.clone()] }),
        )
        .await;
    assert_eq!(cleared.status, 200, "{}", cleared.text());
    assert_eq!(cleared.json()["num_freed"], 1);
    let gone = lab
        .json(
            "POST",
            "/_search/scroll",
            &json!({ "scroll": "1m", "scroll_id": scroll_id }),
        )
        .await;
    assert_eq!(gone.status, 404, "{}", gone.text());
    assert_eq!(gone.error_type(), "search_context_missing_exception");

    // A point-in-time pins a snapshot that survives later writes.
    let opened = lab
        .json("POST", "/ps/_pit?keep_alive=1m", &json!({}))
        .await;
    assert_eq!(opened.status, 200, "{}", opened.text());
    let pit_id = opened.json()["id"].as_str().expect("pit id").to_string();
    assert_eq!(
        put_doc(&lab, "ps", "4", json!({ "n": 4 }), true).await.status,
        201
    );
    let pinned = lab
        .json(
            "POST",
            "/_search",
            &json!({ "pit": { "id": pit_id, "keep_alive": "1m" }, "size": 10 }),
        )
        .await;
    assert_eq!(pinned.status, 200, "{}", pinned.text());
    assert_eq!(pinned.json()["hits"]["total"]["value"], 3);
    assert_eq!(pinned.json()["pit_id"].as_str(), Some(pit_id.as_str()));
    let current = search(&lab, "ps", json!({ "size": 10 })).await;
    assert_eq!(total(&current), 4);

    let closed = lab
        .json("DELETE", "/_pit", &json!({ "id": pit_id.clone() }))
        .await;
    assert_eq!(closed.status, 200, "{}", closed.text());
    assert_eq!(closed.json()["num_freed"], 1);
}

#[tokio::test]
async fn os_probe_script_query() {
    let lab = OsLab::boot().await;
    let reply = lab
        .json(
            "POST",
            "/idx/_search",
            &json!({ "query": { "script": { "script": "1 == 1" } } }),
        )
        .await;
    assert_eq!(reply.status, 400, "{}", reply.text());
    assert_eq!(reply.error_type(), "illegal_argument_exception");
    let reason = reply.error_reason();
    assert!(reason.contains("script"), "{reason}");
    assert!(reason.contains("OS-D6-009"), "{reason}");
}

#[tokio::test]
async fn os_probe_suggester() {
    let lab = OsLab::boot().await;
    let reply = lab
        .json(
            "POST",
            "/idx/_search",
            &json!({ "suggest": { "s": { "text": "helo", "term": { "field": "title" } } } }),
        )
        .await;
    assert_eq!(reply.status, 400, "{}", reply.text());
    assert_eq!(reply.error_type(), "illegal_argument_exception");
    let reason = reply.error_reason();
    assert!(reason.contains("suggest"), "{reason}");
    assert!(reason.contains("OS-D6-010"), "{reason}");
}

#[tokio::test]
async fn os_probe_unsupported_agg() {
    let lab = OsLab::boot().await;
    assert_eq!(create_plain(&lab, "aggprobe").await.status, 200);
    let reply = search(
        &lab,
        "aggprobe",
        json!({ "aggs": { "c": { "significant_terms": { "field": "x" } } } }),
    )
    .await;
    assert_eq!(reply.status, 400, "{}", reply.text());
    let error_type = reply.error_type();
    assert!(
        error_type == "parsing_exception" || error_type == "unsupported_operation",
        "{error_type}: {}",
        reply.text()
    );
    assert!(
        reply.error_reason().contains("significant_terms"),
        "{}",
        reply.error_reason()
    );
}

#[tokio::test]
async fn os_probe_security() {
    let lab = OsLab::boot().await;
    assert_route_refusal(
        &lab.request("GET", "/_plugins/_security/api/securityconfig").await,
        "OS-D13-002",
        "GET /_plugins/_security/api/securityconfig",
    );
}

#[tokio::test]
async fn os_probe_slm() {
    let lab = OsLab::boot().await;
    // Snapshots themselves are real (`OS-D13-003` is `partial`); the lifecycle
    // policy surface is still refused by name.
    assert_route_refusal(
        &lab.json(
            "PUT",
            "/_slm/policy/nightly",
            &json!({"schedule": "0 1 * * *", "name": "<daily-snap-{now/d}>"}),
        )
        .await,
        "OS-D13-003",
        "PUT /_slm/policy/nightly",
    );
    assert_route_refusal(
        &lab.request("GET", "/_slm/policy").await,
        "OS-D13-003",
        "GET /_slm/policy",
    );
}

#[tokio::test]
async fn os_probe_plugin_routes() {
    let lab = OsLab::boot().await;
    assert_route_refusal(
        &lab.request("GET", "/_plugins/_x").await,
        "OS-D14-002",
        "GET /_plugins/_x",
    );
}

#[tokio::test]
async fn os_probe_plugin_zip() {
    let lab = OsLab::boot().await;
    assert_route_refusal(
        &lab.json("POST", "/_plugins/_install", &json!({})).await,
        "OS-D14-001",
        "POST /_plugins/_install",
    );
}

#[tokio::test]
async fn os_probe_cat_other() {
    let lab = OsLab::boot().await;
    // Every FR-OS-1308 table is served now; a documented table outside that
    // list (`_cat/ml`) is still refused by name rather than a plain 404.
    assert_route_refusal(
        &lab.request("GET", "/_cat/ml").await,
        "OS-D1-014",
        "GET /_cat/ml",
    );
}

#[tokio::test]
async fn os_alias_api() {
    let lab = OsLab::boot().await;
    assert_eq!(create_plain(&lab, "aliased").await.status, 200);
    assert_eq!(lab.request("GET", "/_alias").await.status, 200);
    let put = lab
        .json("PUT", "/aliased/_alias/current", &json!({}))
        .await;
    assert_eq!(put.status, 200, "{}", put.text());
    let read = lab.request("GET", "/_alias").await;
    assert_eq!(read.status, 200, "{}", read.text());
    assert!(read.json()["aliased"]["aliases"].get("current").is_some());
}

// ---------------------------------------------------------------------------
// §3 — the tested aggregation subset (`OS-D7-001`, partial)
// ---------------------------------------------------------------------------

#[tokio::test]
async fn os_search_terms_agg() {
    let lab = OsLab::boot().await;
    assert_eq!(
        create(
            &lab,
            "aggs",
            mapping(json!({ "label": { "type": "keyword" } }))
        )
        .await
        .status,
        200
    );
    for (id, label) in [("1", "a"), ("2", "a"), ("3", "b")] {
        let reply = put_doc(&lab, "aggs", id, json!({ "label": label }), true).await;
        assert_eq!(reply.status, 201, "{}", reply.text());
    }

    let reply = search(
        &lab,
        "aggs",
        json!({ "aggs": { "by_label": { "terms": { "field": "label" } } } }),
    )
    .await;
    assert_eq!(reply.status, 200, "{}", reply.text());
    assert_eq!(
        reply.json()["aggregations"]["by_label"]["buckets"],
        json!([
            { "key": "a", "doc_count": 2 },
            { "key": "b", "doc_count": 1 },
        ])
    );
}

#[tokio::test]
async fn os_search_metrics_agg() {
    let lab = OsLab::boot().await;
    assert_eq!(
        create(
            &lab,
            "metrics",
            mapping(json!({
                "n": { "type": "integer" },
                "ts": { "type": "date" },
            }))
        )
        .await
        .status,
        200
    );
    for (id, n, ts) in [
        ("1", 2, "2024-01-01"),
        ("2", 4, "2024-01-01"),
        ("3", 6, "2024-01-02"),
    ] {
        let reply = put_doc(&lab, "metrics", id, json!({ "n": n, "ts": ts }), true).await;
        assert_eq!(reply.status, 201, "{}", reply.text());
    }

    let reply = search(
        &lab,
        "metrics",
        json!({
            "aggs": {
                "s": { "stats": { "field": "n" } },
                "d": { "date_histogram": { "field": "ts", "fixed_interval": "1d" } }
            }
        }),
    )
    .await;
    assert_eq!(reply.status, 200, "{}", reply.text());
    let aggregations = &reply.json()["aggregations"];
    assert_eq!(aggregations["s"]["count"], 3);
    assert_eq!(aggregations["s"]["min"], 2.0);
    assert_eq!(aggregations["s"]["max"], 6.0);
    assert_eq!(aggregations["s"]["avg"], 4.0);
    assert_eq!(aggregations["s"]["sum"], 12.0);
    let buckets = aggregations["d"]["buckets"].as_array().expect("buckets");
    assert_eq!(buckets.len(), 2);
    assert_eq!(buckets[0]["key"], 1_704_067_200_000i64);
    assert_eq!(buckets[0]["doc_count"], 2);
    assert_eq!(buckets[1]["key"], 1_704_153_600_000i64);
    assert_eq!(buckets[1]["doc_count"], 1);
}

// ---------------------------------------------------------------------------
// T245 — no refusal cites an `implemented` row, and every documented refusal
// path names its row
// ---------------------------------------------------------------------------

/// `router::refusal_row` is the single place a documented-but-absent endpoint
/// picks its capability row. Walking it proves that the citation points at a
/// row which really exists and is not `implemented` (an `implemented` row must
/// be asserted by a conformance case, never cited as a refusal).
#[tokio::test]
async fn os_refusals_cite_their_own_row() {
    use spacestorage_handler_elasticsearch::router::refusal_row;
    use spacestorage_search::capability::{Status, ROWS};

    let documented = [
        "/_search/template",
        "/_render/template",
        "/_search_template",
        "/_msearch_template",
        "/_msearch/template",
        "/_search/point_in_time",
        "/_rank_eval",
        "/_clone/backup",
        "/_split/backup",
        "/_shrink/backup",
        "/orders/_clone/backup",
        "/_cluster/pending_tasks",
        "/_template/legacy",
        "/_slm/policy/nightly",
        "/_cat/ml",
        "/orders/_termvectors/1",
        "/_mtermvectors",
        "/_plugins/_cross_cluster_search/remote",
        "/_plugins/_install/plugin.zip",
        "/_plugins/anything",
        "/_security/role/analyst",
        "/_opendistro/_security/x",
    ];
    for path in documented {
        let row = refusal_row(path)
            .unwrap_or_else(|| panic!("[{path}] must be a named refusal, not a plain 404"));
        let capability = ROWS
            .iter()
            .find(|candidate| candidate.feature_id == row)
            .unwrap_or_else(|| panic!("[{path}] cites [{row}], which is not a matrix row"));
        assert_ne!(
            capability.status,
            Status::Implemented,
            "[{path}] cites the implemented row [{row}]; a refusal must cite a non-implemented row"
        );
    }

    // Served paths are `None`: they must reach the real route, not a refusal.
    for path in [
        "/_search",
        "/_cat",
        "/_cat/indices",
        "/_pit",
        "/_search/scroll",
        "/_search/pipeline",
        "/_refresh",
        "/_nodes/plugins",
    ] {
        assert_eq!(refusal_row(path), None, "[{path}] is a served route");
    }

    // Live confirmation for the two rows T245 fixed: the refusals name them.
    let lab = OsLab::boot().await;
    for (path, row) in [
        ("/_search_template", "OS-D6-057"),
        ("/_search/template", "OS-D6-057"),
    ] {
        let reply = lab.json("POST", path, &json!({"id": "t"})).await;
        assert_eq!(reply.status, 400, "{path}: {}", reply.text());
        assert!(
            reply.error_reason().contains(row),
            "{path} must cite {row}: {}",
            reply.text()
        );
    }
}
