//! `023` T071–T075: mapping depth over the live HTTP surface.
//!
//! Every case boots a fresh [`OsLab`] and drives the real router into the real
//! [`IndexEngine`]. The assertions read the mapping the engine returns, so a
//! parameter that is parsed but dropped by `to_json` fails here.

#![cfg(feature = "opensearch")]

mod support;

use serde_json::{json, Value};

use support::os_live::{OsLab, Reply};

async fn create(lab: &OsLab, index: &str, body: Value) -> Reply {
    lab.json("PUT", &format!("/{index}"), &body).await
}

async fn mapping(lab: &OsLab, index: &str) -> Value {
    let reply = lab.request("GET", &format!("/{index}/_mapping")).await;
    assert_eq!(reply.status, 200, "{}", reply.text());
    reply.json()[index]["mappings"].clone()
}

fn properties(lab_mapping: &Value) -> Value {
    lab_mapping["properties"].clone()
}

// ---------------------------------------------------------------------------
// T071/T072 — the datatypes this increment serves end-to-end
// ---------------------------------------------------------------------------

#[tokio::test]
async fn os_mapping_ready_types_accepted() {
    let lab = OsLab::boot().await;
    // Every datatype whose Segment TypeId this build really writes. The
    // later-increment names are covered by `os_probe_mapping_type_depth`.
    let ready = [
        ("text", json!({"type": "text"})),
        ("keyword", json!({"type": "keyword"})),
        ("constant_keyword", json!({"type": "constant_keyword", "value": "fixed"})),
        ("wildcard", json!({"type": "wildcard"})),
        ("long", json!({"type": "long"})),
        ("integer", json!({"type": "integer"})),
        ("double", json!({"type": "double"})),
        ("float", json!({"type": "float"})),
        ("date", json!({"type": "date"})),
        ("boolean", json!({"type": "boolean"})),
        ("ip", json!({"type": "ip"})),
        ("binary", json!({"type": "binary"})),
        ("object", json!({"type": "object", "properties": {"inner": {"type": "keyword"}}})),
        ("nested", json!({"type": "nested", "properties": {"inner": {"type": "keyword"}}})),
        ("alias", json!({"type": "alias", "path": "target"})),
    ];

    for (name, body) in ready {
        let index = format!("ready-{name}");
        let mut field_props = serde_json::Map::new();
        if name == "alias" {
            field_props.insert("target".into(), json!({"type": "keyword"}));
        }
        field_props.insert(name.into(), body);
        let reply = create(
            &lab,
            &index,
            json!({"settings": {"number_of_replicas": 0}, "mappings": {"properties": field_props}}),
        )
        .await;
        assert_eq!(reply.status, 200, "{name}: {}", reply.text());
        let props = properties(&mapping(&lab, &index).await);
        assert_eq!(props[name]["type"], name, "{name}: {props}");
        if name == "object" || name == "nested" {
            assert_eq!(props[name]["properties"]["inner"]["type"], "keyword");
        }
        if name == "alias" {
            assert_eq!(props[name]["path"], "target");
        }
    }
}

// ---------------------------------------------------------------------------
// T073 — every parameter survives parse → store → GET mapping
// ---------------------------------------------------------------------------

#[tokio::test]
async fn os_mapping_full_parameter_round_trip() {
    let lab = OsLab::boot().await;
    let body = json!({
        "settings": {"number_of_replicas": 0},
        "mappings": {"properties": {
            "title": {
                "type": "text",
                "analyzer": "standard",
                "search_analyzer": "simple",
                "search_quote_analyzer": "keyword",
                "index_options": "offsets",
                "term_vector": "with_positions_offsets",
                "similarity": "BM25",
                "position_increment_gap": 100
            },
            "tag": {
                "type": "keyword",
                "normalizer": "lowercase",
                "eager_global_ordinals": true,
                "ignore_above": 64,
                "doc_values": true,
                "store": true,
                "norms": false,
                "meta": {"role": "tag"}
            },
            "count": {
                "type": "integer",
                "null_value": 0,
                "coerce": false,
                "ignore_malformed": true
            },
            "when": {"type": "date", "format": "strict_date_optional_time||epoch_millis"},
            "fixed": {"type": "constant_keyword", "value": "fixed"},
            "body": {"type": "text", "copy_to": ["title"]},
            "shapes": {
                "type": "object",
                "dynamic": "strict",
                "properties": {"inner": {"type": "long"}}
            }
        }}
    });
    assert_eq!(create(&lab, "params", body).await.status, 200);
    assert_eq!(
        properties(&mapping(&lab, "params").await),
        json!({
            "title": {
                "type": "text",
                "index_options": "offsets",
                "term_vector": "with_positions_offsets",
                "similarity": "BM25",
                "analyzer": "standard",
                "search_analyzer": "simple",
                "search_quote_analyzer": "keyword",
                "position_increment_gap": 100
            },
            "tag": {
                "type": "keyword",
                "doc_values": true,
                "store": true,
                "norms": false,
                "eager_global_ordinals": true,
                "ignore_above": 64,
                "normalizer": "lowercase",
                "meta": {"role": "tag"}
            },
            "count": {
                "type": "integer",
                "ignore_malformed": true,
                "null_value": 0,
                "coerce": false
            },
            "when": {"type": "date", "format": "strict_date_optional_time||epoch_millis"},
            "fixed": {"type": "constant_keyword", "value": "fixed"},
            "body": {"type": "text", "copy_to": ["title"]},
            "shapes": {
                "type": "object",
                "dynamic": "strict",
                "properties": {"inner": {"type": "long"}}
            }
        })
    );
}

// ---------------------------------------------------------------------------
// T074 — additive-only merge, `_meta` merged key by key
// ---------------------------------------------------------------------------

#[tokio::test]
async fn os_mapping_additive_merge_and_meta() {
    let lab = OsLab::boot().await;
    let created = create(
        &lab,
        "merged",
        json!({
            "settings": {"number_of_replicas": 0},
            "mappings": {
                "meta": {"owner": "search", "nested": {"x": 1}},
                "properties": {
                    "a": {"type": "keyword", "meta": {"role": "key"}},
                    "title": {"type": "text"}
                }
            }
        }),
    )
    .await;
    assert_eq!(created.status, 200, "{}", created.text());

    let updated = lab
        .json(
            "PUT",
            "/merged/_mapping",
            &json!({
                "meta": {"nested": {"y": 2}, "rev": 3},
                "properties": {
                    "a": {"type": "keyword", "ignore_above": 50, "meta": {"tier": "gold"}},
                    "b": {"type": "long"},
                    "title": {"type": "text", "fields": {"raw": {"type": "keyword"}}}
                }
            }),
        )
        .await;
    assert_eq!(updated.status, 200, "{}", updated.text());
    assert_eq!(updated.json()["acknowledged"], true);

    let got = mapping(&lab, "merged").await;
    assert_eq!(
        got["meta"],
        json!({"owner": "search", "nested": {"x": 1, "y": 2}, "rev": 3})
    );
    let props = properties(&got);
    assert_eq!(props["a"]["ignore_above"], 50);
    assert_eq!(props["a"]["meta"], json!({"role": "key", "tier": "gold"}));
    assert_eq!(props["b"]["type"], "long");
    assert_eq!(props["title"]["fields"]["raw"]["type"], "keyword");

    // A structural change is still refused, and the refusal names the field
    // and the `010` transform (not a silent overwrite).
    let conflict = lab
        .json(
            "PUT",
            "/merged/_mapping",
            &json!({"properties": {"b": {"type": "keyword"}}}),
        )
        .await;
    assert_eq!(conflict.status, 400);
    assert_eq!(conflict.error_type(), "illegal_argument_exception");
    assert!(
        conflict.error_reason().contains("mapping conflict on field [b]"),
        "{}",
        conflict.error_reason()
    );
}

#[tokio::test]
async fn os_mapping_analyzer_change_refused() {
    let lab = OsLab::boot().await;
    assert_eq!(
        create(
            &lab,
            "analyzed",
            json!({
                "mappings": {"properties": {
                    "t": {"type": "text", "analyzer": "standard"},
                    "k": {"type": "keyword", "normalizer": "lowercase"}
                }}
            }),
        )
        .await
        .status,
        200
    );

    for (field, update) in [
        ("t", json!({"type": "text", "analyzer": "simple"})),
        ("k", json!({"type": "keyword", "normalizer": "asciifolding"})),
    ] {
        let reply = lab
            .json(
                "PUT",
                "/analyzed/_mapping",
                &json!({"properties": {field: update}}),
            )
            .await;
        assert_eq!(reply.status, 400, "{field}: {}", reply.text());
        assert_eq!(reply.error_type(), "illegal_argument_exception");
        let reason = reply.error_reason();
        assert!(
            reason.contains(&format!("mapping conflict on field [{field}]")),
            "{field}: {reason}"
        );
        assert!(reason.contains("010 transform"), "{field}: {reason}");
    }
}

// ---------------------------------------------------------------------------
// T075 — mapping-level validation with a per-field error
// ---------------------------------------------------------------------------

#[tokio::test]
async fn os_mapping_ignore_above_only_on_strings() {
    let lab = OsLab::boot().await;
    let reply = create(
        &lab,
        "bad-ignore",
        json!({"mappings": {"properties": {"n": {"type": "long", "ignore_above": 10}}}}),
    )
    .await;
    assert_eq!(reply.status, 400, "{}", reply.text());
    assert_eq!(reply.error_type(), "mapper_parsing_exception");
    let reason = reply.error_reason();
    assert!(reason.contains("ignore_above"), "{reason}");
    assert!(reason.contains("[n]"), "{reason}");
    assert!(reason.contains("long"), "{reason}");

    // `ip` is string-indexed in this build, so `ignore_above` is legal there
    // (the shipped `numerics.json` fixture relies on it).
    let ip = create(
        &lab,
        "ip-ignore",
        json!({"mappings": {"properties": {"addr": {"type": "ip", "ignore_above": 45}}}}),
    )
    .await;
    assert_eq!(ip.status, 200, "{}", ip.text());
}

#[tokio::test]
async fn os_mapping_validation_names_field_and_pointer() {
    let lab = OsLab::boot().await;

    let bad_format = create(
        &lab,
        "bad-format",
        json!({"mappings": {"properties": {"when": {"type": "date", "format": "strict_date_optional_time||bogus"}}}}),
    )
    .await;
    assert_eq!(bad_format.status, 400);
    assert_eq!(bad_format.error_type(), "mapper_parsing_exception");
    assert!(
        bad_format.error_reason().contains("bogus")
            && bad_format.error_reason().contains("[when]"),
        "{}",
        bad_format.error_reason()
    );

    let bad_null = create(
        &lab,
        "bad-null",
        json!({"mappings": {"properties": {"n": {"type": "boolean", "null_value": "nope"}}}}),
    )
    .await;
    assert_eq!(bad_null.status, 400);
    assert!(
        bad_null.error_reason().contains("null_value")
            && bad_null.error_reason().contains("[n]"),
        "{}",
        bad_null.error_reason()
    );

    let bad_copy = create(
        &lab,
        "bad-copy",
        json!({"mappings": {"properties": {"src": {"type": "text", "copy_to": ["absent"]}}}}),
    )
    .await;
    assert_eq!(bad_copy.status, 400);
    assert!(
        bad_copy.error_reason().contains("copy_to")
            && bad_copy.error_reason().contains("[absent]"),
        "{}",
        bad_copy.error_reason()
    );

    // Nested under nested is a legal graph.
    let nested = create(
        &lab,
        "nested-ok",
        json!({"mappings": {"properties": {
            "outer": {"type": "nested", "properties": {
                "inner": {"type": "nested", "properties": {"v": {"type": "keyword"}}}
            }}
        }}}),
    )
    .await;
    assert_eq!(nested.status, 200, "{}", nested.text());
}

// ---------------------------------------------------------------------------
// T073/T075 — unknown parameters and types are refused by name
// ---------------------------------------------------------------------------

#[tokio::test]
async fn os_mapping_unknown_parameter_and_type_refused() {
    let lab = OsLab::boot().await;

    let param = create(
        &lab,
        "unknown-param",
        json!({"mappings": {"properties": {"f": {"type": "keyword", "bogus_param": true}}}}),
    )
    .await;
    assert_eq!(param.status, 400, "{}", param.text());
    assert_eq!(param.error_type(), "mapper_parsing_exception");
    assert!(
        param.error_reason().contains("unknown parameter [bogus_param]")
            && param.error_reason().contains("field [f]"),
        "{}",
        param.error_reason()
    );

    let ty = create(
        &lab,
        "unknown-type",
        json!({"mappings": {"properties": {"f": {"type": "half_float_typo"}}}}),
    )
    .await;
    assert_eq!(ty.status, 400, "{}", ty.text());
    assert_eq!(ty.error_type(), "mapper_parsing_exception");
    assert!(
        ty.error_reason().contains("unknown field type [half_float_typo]")
            && ty.error_reason().contains("field [f]"),
        "{}",
        ty.error_reason()
    );
}
