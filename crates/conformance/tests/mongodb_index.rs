//! MongoDB conformance (`026`) — indexes and query planning (US4: T058–T063).
//!
//! Every case drives the real `MongoDbHandler` over OP_MSG with an
//! authenticated SCRAM session. Catalog assertions read the shared
//! `ContainerCatalog` directly; behavior assertions go through the wire.

mod support;

use spacestorage_handler_mongodb::bson::{Bson, DateTime, Document, doc};
use support::mongodb_live::{MongoConn, MongoLab};

async fn authenticated_lab() -> (MongoLab, MongoConn) {
    let lab = MongoLab::start().await;
    let mut conn = lab.connect().await;
    conn.authenticate("demo", "demo", "admin").await;
    (lab, conn)
}

fn first_batch(reply: &Document) -> Vec<Document> {
    reply
        .get_document("cursor")
        .expect("cursor reply")
        .get_array("firstBatch")
        .expect("firstBatch")
        .iter()
        .map(|value| value.as_document().cloned().expect("document batch item"))
        .collect()
}

fn ids(reply: &Document) -> Vec<i64> {
    let mut ids: Vec<i64> = first_batch(reply)
        .iter()
        .filter_map(|doc| doc.get("_id"))
        .map(|value| match value {
            Bson::Int32(v) => *v as i64,
            Bson::Int64(v) => *v,
            Bson::String(text) => text.parse().unwrap_or(-1),
            other => panic!("unexpected _id {other:?}"),
        })
        .collect();
    ids.sort_unstable();
    ids
}

/// An integer field accepted as either BSON int width (the closed contract
/// fixes accumulator semantics, not `int32` vs `int64`).
fn int_field(document: &Document, field: &str) -> i64 {
    match document.get(field).expect("integer field") {
        Bson::Int32(value) => *value as i64,
        Bson::Int64(value) => *value,
        other => panic!("expected an integer {field}, got {other:?}"),
    }
}

fn write_errors(reply: &Document) -> Vec<Document> {    reply
        .get_array("writeErrors")
        .map(|items| {
            items
                .iter()
                .map(|item| item.as_document().cloned().expect("write error document"))
                .collect()
        })
        .unwrap_or_default()
}

async fn insert_docs(conn: &mut MongoConn, collection: &str, docs: Vec<Document>) -> Document {
    conn.command_with_sequences(
        "demo",
        doc! { "insert": collection },
        vec![("documents".to_string(), docs)],
    )
    .await
}

async fn update_specs(conn: &mut MongoConn, collection: &str, specs: Vec<Document>) -> Document {
    conn.command_with_sequences(
        "demo",
        doc! { "update": collection },
        vec![("updates".to_string(), specs)],
    )
    .await
}

fn find_filter(collection: &str, filter: Document) -> Document {
    doc! { "find": collection, "filter": Bson::Document(filter) }
}

/// The `name` field of every `listIndexes` batch entry.
fn index_names(reply: &Document) -> Vec<String> {
    let mut names: Vec<String> = first_batch(reply)
        .iter()
        .map(|index| index.get_str("name").expect("index name").to_string())
        .collect();
    names.sort();
    names
}

fn hex_lower(bytes: &[u8]) -> String {
    let mut out = String::with_capacity(bytes.len() * 2);
    for byte in bytes {
        out.push_str(&format!("{byte:02x}"));
    }
    out
}

/// The index sidecar container of `collection`, when it exists.
fn sidecar_keys(lab: &MongoLab, collection: &str) -> Vec<String> {
    let catalog = lab.catalog.read().expect("catalog");
    let sidecar = catalog
        .describe("demo", &format!("__mdb.idx.{collection}"))
        .expect("index sidecar exists");
    assert_eq!(
        sidecar.model,
        spacestorage_types::L3Model::KvStore,
        "the sidecar is a kv_store sibling"
    );
    catalog.keys(sidecar.id).expect("sidecar keys")
}

/// MDB-IDX-001 / FR-MDB-060/055/101: single-field, compound, unique, multikey,
/// and TTL indexes are stored in `__mdb.idx.<collection>` as `kv_store`
/// definitions, and `listIndexes` always reports the synthesized unique `_id_`.
#[tokio::test]
async fn index_kinds() {
    let (lab, mut conn) = authenticated_lab().await;
    let inserted = insert_docs(
        &mut conn,
        "indexed",
        vec![
            doc! {"_id": 1i32, "a": 1i32, "b": 2i32, "u": "one", "tags": ["red", "blue"]},
            doc! {"_id": 2i32, "a": 2i32, "b": 1i32, "u": "two", "tags": ["green"]},
        ],
    )
    .await;
    assert_eq!(inserted.get_i32("n").expect("n"), 2, "{inserted:?}");

    // `_id_` exists before any `createIndexes` call (FR-MDB-055).
    let listed = conn
        .command("demo", doc! {"listIndexes": "indexed"})
        .await;
    assert_eq!(listed.get_f64("ok").expect("ok"), 1.0, "{listed:?}");
    assert_eq!(index_names(&listed), vec!["_id_"]);
    assert_eq!(
        first_batch(&listed)[0].get_bool("unique").expect("unique"),
        true
    );

    let created = conn
        .command(
            "demo",
            doc! {
                "createIndexes": "indexed",
                "indexes": [
                    {"key": {"a": 1i32}, "name": "a_1"},
                    {"key": {"a": 1i32, "b": -1i32}, "name": "ab"},
                    {"key": {"u": 1i32}, "name": "u_1", "unique": true},
                    {"key": {"tags": 1i32}, "name": "tags_1"},
                    {"key": {"when": 1i32}, "name": "when_1", "expireAfterSeconds": 1i64},
                ],
            },
        )
        .await;
    assert_eq!(created.get_f64("ok").expect("ok"), 1.0, "{created:?}");
    assert_eq!(created.get_i32("numIndexesBefore").expect("before"), 1);
    assert_eq!(created.get_i32("numIndexesAfter").expect("after"), 6);

    let listed = conn
        .command("demo", doc! {"listIndexes": "indexed"})
        .await;
    assert_eq!(
        index_names(&listed),
        vec!["_id_", "a_1", "ab", "tags_1", "u_1", "when_1"]
    );

    // The definitions live as `__def/` rows in the `kv_store` sibling.
    let keys = sidecar_keys(&lab, "indexed");
    for name in ["a_1", "ab", "u_1", "tags_1", "when_1"] {
        assert!(
            keys.contains(&format!("__def/{name}")),
            "missing __def/{name} in {keys:?}"
        );
    }
    // Every definition was backfilled for the existing two documents.
    assert!(
        keys.iter().filter(|key| key.starts_with("k/")).count() >= 10,
        "backfill wrote index entries: {keys:?}"
    );

    // Multikey is detected from array values, not from a flag: both elements
    // of `tags` resolve through the index to the same document.
    let red = conn
        .command("demo", find_filter("indexed", doc! {"tags": "red"}))
        .await;
    assert_eq!(ids(&red), vec![1]);
    let blue = conn
        .command("demo", find_filter("indexed", doc! {"tags": "blue"}))
        .await;
    assert_eq!(ids(&blue), vec![1]);

    // A TTL definition keeps its `expireAfterSeconds` on the wire.
    let when = first_batch(&listed)
        .into_iter()
        .find(|index| index.get_str("name").ok() == Some("when_1"))
        .expect("when_1 listed");
    assert_eq!(when.get_i64("expireAfterSeconds").expect("ttl"), 1);

    // Re-creating an identical definition is idempotent (no second index).
    let again = conn
        .command(
            "demo",
            doc! {
                "createIndexes": "indexed",
                "indexes": [{"key": {"a": 1i32}, "name": "a_1"}],
            },
        )
        .await;
    assert_eq!(again.get_f64("ok").expect("ok"), 1.0, "{again:?}");
    assert_eq!(again.get_i32("numIndexesAfter").expect("after"), 6);

    // A same-name index with a different key is a conflict, and the original
    // definition is untouched.
    let conflict = conn
        .command(
            "demo",
            doc! {
                "createIndexes": "indexed",
                "indexes": [{"key": {"a": -1i32}, "name": "a_1"}],
            },
        )
        .await;
    assert_eq!(conflict.get_i32("code").expect("code"), 85, "{conflict:?}");
}

/// MDB-IDX-002 / FR-MDB-101 / SC-MDB-004: a unique violation is error `11000`
/// and the conflicting document is never written — on insert and on update,
/// in every trial.
#[tokio::test]
async fn duplicate_key() {
    let (lab, mut conn) = authenticated_lab().await;
    let created = conn
        .command(
            "demo",
            doc! {
                "createIndexes": "dupes",
                "indexes": [
                    {"key": {"u": 1i32}, "name": "u_1", "unique": true},
                    {"key": {"n": 1i32}, "name": "n_1", "unique": true},
                ],
            },
        )
        .await;
    // The collection does not exist yet: `createIndexes` is NamespaceNotFound.
    assert_eq!(created.get_i32("code").expect("code"), 26, "{created:?}");

    let seeded = insert_docs(
        &mut conn,
        "dupes",
        vec![
            doc! {"_id": 1i32, "u": "x", "n": 1i32},
            doc! {"_id": 2i32, "u": "y", "n": 2i32},
        ],
    )
    .await;
    assert_eq!(seeded.get_i32("n").expect("n"), 2, "{seeded:?}");
    let created = conn
        .command(
            "demo",
            doc! {
                "createIndexes": "dupes",
                "indexes": [
                    {"key": {"u": 1i32}, "name": "u_1", "unique": true},
                    {"key": {"n": 1i32}, "name": "n_1", "unique": true},
                ],
            },
        )
        .await;
    assert_eq!(created.get_f64("ok").expect("ok"), 1.0, "{created:?}");

    // 100% of trials: the write error is `11000`, nothing is inserted.
    for trial in 0..20i32 {
        let id = 100 + trial;
        let reply = insert_docs(
            &mut conn,
            "dupes",
            vec![doc! {"_id": id, "u": "x", "n": (1000 + trial)}],
        )
        .await;
        assert_eq!(reply.get_i32("n").expect("n"), 0, "{reply:?}");
        let errors = write_errors(&reply);
        assert_eq!(errors.len(), 1, "{reply:?}");
        assert_eq!(errors[0].get_i32("code").expect("code"), 11000);
        assert!(
            errors[0]
                .get_str("errmsg")
                .expect("errmsg")
                .contains("duplicate_key:u_1"),
            "{errors:?}"
        );
    }
    let all = conn.find_all("demo", "dupes").await;
    assert_eq!(ids(&all), vec![1, 2], "no conflicting document was written");

    // An `int32` and a `double` with the same numeric value collide too.
    let reply = insert_docs(
        &mut conn,
        "dupes",
        vec![doc! {"_id": 3i32, "u": "z", "n": 1.0f64}],
    )
    .await;
    assert_eq!(reply.get_i32("n").expect("n"), 0, "{reply:?}");
    assert_eq!(write_errors(&reply)[0].get_i32("code").expect("code"), 11000);
    assert!(
        write_errors(&reply)[0]
            .get_str("errmsg")
            .expect("errmsg")
            .contains("duplicate_key:n_1"),
        "{reply:?}"
    );

    // Update to a conflicting value fails and leaves the stored document as-is.
    let updated = update_specs(
        &mut conn,
        "dupes",
        vec![doc! {"q": {"_id": 2i32}, "u": {"$set": {"u": "x"}}}],
    )
    .await;
    assert_eq!(updated.get_i32("nModified").expect("nModified"), 0, "{updated:?}");
    assert_eq!(
        write_errors(&updated)[0].get_i32("code").expect("code"),
        11000
    );
    let second = conn
        .command("demo", find_filter("dupes", doc! {"_id": 2i32}))
        .await;
    assert_eq!(
        first_batch(&second)[0].get_str("u").expect("u"),
        "y",
        "the rejected update did not write"
    );

    // `_id` behaves like a unique index even though it has no sidecar entry.
    let reply = insert_docs(&mut conn, "dupes", vec![doc! {"_id": 1i32}]).await;
    assert_eq!(reply.get_i32("n").expect("n"), 0, "{reply:?}");
    assert!(
        write_errors(&reply)[0]
            .get_str("errmsg")
            .expect("errmsg")
            .contains("duplicate_key:_id_"),
        "{reply:?}"
    );
    assert!(
        lab.catalog
            .read()
            .expect("catalog")
            .describe("demo", "dupes")
            .is_ok()
    );
}

/// MDB-IDX-003 / FR-MDB-061: `explain` reports `IXSCAN` for a compound-index
/// prefix and `COLLSCAN` when no index can serve the predicate.
#[tokio::test]
async fn explain_prefix() {
    let (_lab, mut conn) = authenticated_lab().await;
    insert_docs(
        &mut conn,
        "explained",
        vec![
            doc! {"_id": 1i32, "a": 1i32, "b": 2i32},
            doc! {"_id": 2i32, "a": 2i32, "b": 2i32},
        ],
    )
    .await;
    let created = conn
        .command(
            "demo",
            doc! {
                "createIndexes": "explained",
                "indexes": [{"key": {"a": 1i32, "b": 1i32}, "name": "ab"}],
            },
        )
        .await;
    assert_eq!(created.get_f64("ok").expect("ok"), 1.0, "{created:?}");

    let explain = |filter: Document| find_filter("explained", filter);
    let prefix = conn
        .command(
            "demo",
            doc! {"explain": Bson::Document(explain(doc! {"a": 1i32}))},
        )
        .await;
    let winning = prefix
        .get_document("queryPlanner")
        .expect("queryPlanner")
        .get_document("winningPlan")
        .expect("winningPlan");
    assert_eq!(winning.get_str("stage").expect("stage"), "IXSCAN", "{prefix:?}");
    assert_eq!(winning.get_str("indexName").expect("indexName"), "ab");
    assert_eq!(
        prefix
            .get_document("queryPlanner")
            .expect("queryPlanner")
            .get_str("namespace")
            .expect("namespace"),
        "demo.explained"
    );
    assert_eq!(
        prefix
            .get_document("queryPlanner")
            .expect("queryPlanner")
            .get_bool("indexFilterSet")
            .expect("indexFilterSet"),
        false
    );

    let full = conn
        .command(
            "demo",
            doc! {"explain": Bson::Document(explain(doc! {"a": 1i32, "b": 2i32}))},
        )
        .await;
    let winning = full
        .get_document("queryPlanner")
        .expect("queryPlanner")
        .get_document("winningPlan")
        .expect("winningPlan");
    assert_eq!(winning.get_str("stage").expect("stage"), "IXSCAN", "{full:?}");

    for filter in [doc! {"b": 1i32}, doc! {}] {
        let reply = conn
            .command(
                "demo",
                doc! {"explain": Bson::Document(explain(filter.clone()))},
            )
            .await;
        let winning = reply
            .get_document("queryPlanner")
            .expect("queryPlanner")
            .get_document("winningPlan")
            .expect("winningPlan");
        assert_eq!(
            winning.get_str("stage").expect("stage"),
            "COLLSCAN",
            "filter {filter:?} has no usable prefix: {reply:?}"
        );
    }

    // The prefix access path returns exactly the rows the filter admits.
    let found = conn
        .command("demo", find_filter("explained", doc! {"a": 1i32}))
        .await;
    assert_eq!(ids(&found), vec![1], "{found:?}");
    let found = conn
        .command(
            "demo",
            find_filter("explained", doc! {"a": 1i32, "b": 2i32}),
        )
        .await;
    assert_eq!(ids(&found), vec![1], "{found:?}");
    let found = conn
        .command("demo", find_filter("explained", doc! {"b": 2i32}))
        .await;
    assert_eq!(ids(&found), vec![1, 2], "{found:?}");

    // `explain` on an aggregate uses the same planning path.
    let aggregate = conn
        .command(
            "demo",
            doc! {
                "explain": {
                    "aggregate": "explained",
                    "pipeline": [{"$match": {"a": 1i32}}],
                    "cursor": {},
                },
            },
        )
        .await;
    let winning = aggregate
        .get_document("queryPlanner")
        .expect("queryPlanner")
        .get_document("winningPlan")
        .expect("winningPlan");
    assert_eq!(
        winning.get_str("stage").expect("stage"),
        "IXSCAN",
        "{aggregate:?}"
    );
    assert_eq!(winning.get_str("indexName").expect("indexName"), "ab");
}

/// MDB-IDX-004 / FR-MDB-102 / SC-MDB-006: an expired TTL instant hides the
/// document from `find`, `aggregate`, and the `_id` path at once, and the
/// background sweep removes the row and its index entries.
#[tokio::test]
async fn ttl_visibility() {
    let (lab, mut conn) = authenticated_lab().await;
    let now = DateTime::now().timestamp_millis();
    let expired = DateTime::from_millis(now - 3_600_000);
    let fresh = DateTime::from_millis(now + 3_600_000);
    let inserted = insert_docs(
        &mut conn,
        "ttl",
        vec![
            doc! {"_id": "old", "when": Bson::DateTime(expired)},
            doc! {"_id": "fresh", "when": Bson::DateTime(fresh)},
        ],
    )
    .await;
    assert_eq!(inserted.get_i32("n").expect("n"), 2, "{inserted:?}");
    let created = conn
        .command(
            "demo",
            doc! {
                "createIndexes": "ttl",
                "indexes": [
                    {"key": {"when": 1i32}, "name": "when_1", "expireAfterSeconds": 1i64},
                ],
            },
        )
        .await;
    assert_eq!(created.get_f64("ok").expect("ok"), 1.0, "{created:?}");

    // Immediate visibility: expired is gone before any sweep runs.
    let all = conn.find_all("demo", "ttl").await;
    let kept: Vec<String> = first_batch(&all)
        .iter()
        .map(|doc| doc.get_str("_id").expect("_id").to_string())
        .collect();
    assert_eq!(kept, vec!["fresh"], "{all:?}");

    let by_id = conn
        .command("demo", find_filter("ttl", doc! {"_id": "old"}))
        .await;
    assert!(
        first_batch(&by_id).is_empty(),
        "the `_id` path must not serve a TTL-expired document: {by_id:?}"
    );
    let by_id = conn
        .command("demo", find_filter("ttl", doc! {"_id": "fresh"}))
        .await;
    assert_eq!(first_batch(&by_id).len(), 1);

    let aggregated = conn
        .command(
            "demo",
            doc! {
                "aggregate": "ttl",
                "pipeline": [{"$match": {"_id": "old"}}],
                "cursor": {},
            },
        )
        .await;
    assert!(
        first_batch(&aggregated).is_empty(),
        "aggregation must not see a TTL-expired document: {aggregated:?}"
    );
    let aggregated = conn
        .command(
            "demo",
            doc! {
                "aggregate": "ttl",
                "pipeline": [{"$group": {"_id": null, "n": {"$sum": 1}}}],
                "cursor": {},
            },
        )
        .await;
    let batch = first_batch(&aggregated);
    assert_eq!(batch.len(), 1, "{aggregated:?}");
    assert_eq!(int_field(&batch[0], "n"), 1);

    // The background sweep physically deletes the expired row and its entries.
    // The production node runs this every 30 s (T069); the lab calls it here so
    // deletion is observable without waiting for a tick.
    let removed = lab.sweep_ttl();
    assert!(removed >= 1, "sweep removed {removed} entries");
    {
        let catalog = lab.catalog.read().expect("catalog");
        let container = catalog.describe("demo", "ttl").expect("collection");
        let keys = catalog.keys(container.id).expect("keys");
        assert_eq!(keys, vec!["fresh".to_string()], "{keys:?}");
        let sidecar = catalog
            .describe("demo", "__mdb.idx.ttl")
            .expect("sidecar");
        let entries = catalog.keys(sidecar.id).expect("entries");
        let old_suffix = format!("/{}", hex_lower(b"old"));
        assert!(
            !entries.iter().any(|entry| entry.starts_with("k/")
                && entry.ends_with(&old_suffix)),
            "expired index entries removed: {entries:?}"
        );
        assert!(
            entries
                .iter()
                .any(|entry| entry.starts_with("k/") && entry.ends_with(&format!("/{}", hex_lower(b"fresh")))),
            "the fresh document keeps its entry: {entries:?}"
        );
    }
    let all = conn.find_all("demo", "ttl").await;
    assert_eq!(first_batch(&all).len(), 1, "{all:?}");

    // A non-TTL index never expires a document.
    let created = conn
        .command(
            "demo",
            doc! {
                "createIndexes": "ttl",
                "indexes": [{"key": {"_id": 1i32}, "name": "id_copy"}],
            },
        )
        .await;
    assert_eq!(created.get_f64("ok").expect("ok"), 1.0, "{created:?}");
    assert_eq!(lab.sweep_ttl(), 0, "nothing else is expired");
}

/// MDB-IDX-005 / FR-MDB-062: geospatial, text, hashed, partial, wildcard, and
/// collation options are refused by name before any definition is written.
#[tokio::test]
async fn index_kind_refused() {
    let (lab, mut conn) = authenticated_lab().await;
    insert_docs(&mut conn, "refused", vec![doc! {"_id": 1i32, "a": 1i32}]).await;

    let refusals: Vec<(Document, &str)> = vec![
        (doc! {"key": {"loc": "2dsphere"}}, "2dsphere"),
        (doc! {"key": {"loc": "2d"}}, "2d"),
        (doc! {"key": {"loc": "geoHaystack"}}, "geoHaystack"),
        (doc! {"key": {"body": "text"}}, "text"),
        (doc! {"key": {"h": "hashed"}}, "hashed"),
        (doc! {"key": {"w": "wildcard"}}, "wildcard"),
        (doc! {"key": {"a": 1i32}, "partialFilterExpression": {"a": {"$gt": 0i32}}}, "partialFilterExpression"),
        (doc! {"key": {"a": 1i32}, "collation": {"locale": "en"}}, "collation"),
        (doc! {"key": {"a": 1i32, "b": 1i32}, "expireAfterSeconds": 5i64}, "expireAfterSeconds"),
        (doc! {"key": {"a": 2i32}}, "2"),
    ];
    for (index, name) in refusals {
        let reply = conn
            .command(
                "demo",
                doc! {
                    "createIndexes": "refused",
                    "indexes": [index.clone()],
                },
            )
            .await;
        assert_eq!(reply.get_f64("ok").expect("ok"), 0.0, "{index:?}: {reply:?}");
        assert_eq!(
            reply.get_i32("code").expect("code"),
            115,
            "{index:?}: {reply:?}"
        );
        let errmsg = reply.get_str("errmsg").expect("errmsg");
        assert!(
            errmsg.contains(&format!("not_supported:{name}")),
            "refusal must name {name}: {errmsg}"
        );
    }

    // Priority: an unlisted option that keeps the first index's shape cannot
    // leave a definition behind, and the catalog still has only `_id_`.
    let listed = conn
        .command("demo", doc! {"listIndexes": "refused"})
        .await;
    assert_eq!(index_names(&listed), vec!["_id_"], "{listed:?}");
    assert_eq!(lab.sweep_ttl(), 0);
}

/// data-model §2/§4, FR-MDB-034/035: `dropIndexes` removes definitions and
/// entries, never `_id_`; a missing collection is `NamespaceNotFound`; a
/// `create` under a reserved `__mdb.` name is `InvalidNamespace`.
#[tokio::test]
async fn drop_indexes_updates_catalog() {
    let (lab, mut conn) = authenticated_lab().await;
    insert_docs(
        &mut conn,
        "dropped",
        vec![
            doc! {"_id": 1i32, "u": "one", "a": 5i32},
            doc! {"_id": 2i32, "u": "two", "a": 6i32},
        ],
    )
    .await;
    let created = conn
        .command(
            "demo",
            doc! {
                "createIndexes": "dropped",
                "indexes": [
                    {"key": {"u": 1i32}, "name": "u_1", "unique": true},
                    {"key": {"a": 1i32}, "name": "a_1"},
                ],
            },
        )
        .await;
    assert_eq!(created.get_f64("ok").expect("ok"), 1.0, "{created:?}");

    let keys = sidecar_keys(&lab, "dropped");
    let a_prefix = format!("k/{}/", hex_lower(b"__def/a_1"));
    let u_prefix = format!("k/{}/", hex_lower(b"__def/u_1"));
    assert_eq!(
        keys.iter().filter(|key| key.starts_with(&a_prefix)).count(),
        2,
        "one entry per document for a_1: {keys:?}"
    );
    assert_eq!(
        keys.iter().filter(|key| key.starts_with(&u_prefix)).count(),
        2,
        "one entry per document for u_1: {keys:?}"
    );

    let dropped = conn
        .command("demo", doc! {"dropIndexes": "dropped", "index": "a_1"})
        .await;
    assert_eq!(dropped.get_f64("ok").expect("ok"), 1.0, "{dropped:?}");
    assert_eq!(dropped.get_i32("nIndexesWas").expect("was"), 3, "{dropped:?}");
    let keys = sidecar_keys(&lab, "dropped");
    assert!(
        !keys.contains(&"__def/a_1".to_string()),
        "definition removed: {keys:?}"
    );
    assert_eq!(
        keys.iter().filter(|key| key.starts_with(&a_prefix)).count(),
        0,
        "entries removed: {keys:?}"
    );
    assert_eq!(
        keys.iter().filter(|key| key.starts_with(&u_prefix)).count(),
        2
    );
    let listed = conn
        .command("demo", doc! {"listIndexes": "dropped"})
        .await;
    assert_eq!(index_names(&listed), vec!["_id_", "u_1"]);

    // `_id_` cannot be dropped; unknown names are `IndexNotFound` (27).
    let implicit = conn
        .command("demo", doc! {"dropIndexes": "dropped", "index": "_id_"})
        .await;
    assert_eq!(implicit.get_i32("code").expect("code"), 72, "{implicit:?}");
    assert!(
        implicit
            .get_str("errmsg")
            .expect("errmsg")
            .contains("cannot_drop:_id_"),
        "{implicit:?}"
    );
    let unknown = conn
        .command("demo", doc! {"dropIndexes": "dropped", "index": "missing_1"})
        .await;
    assert_eq!(unknown.get_i32("code").expect("code"), 27, "{unknown:?}");

    // `*` drops every non-implicit index and nothing else.
    let all = conn
        .command("demo", doc! {"dropIndexes": "dropped", "index": "*"})
        .await;
    assert_eq!(all.get_f64("ok").expect("ok"), 1.0, "{all:?}");
    let listed = conn
        .command("demo", doc! {"listIndexes": "dropped"})
        .await;
    assert_eq!(index_names(&listed), vec!["_id_"]);
    let keys = sidecar_keys(&lab, "dropped");
    assert!(
        !keys.iter().any(|key| key.starts_with("k/")),
        "all entries removed: {keys:?}"
    );
    // The documents themselves are untouched and still findable.
    let found = conn.find_all("demo", "dropped").await;
    assert_eq!(ids(&found), vec![1, 2]);

    // Missing collection: `createIndexes` and `listIndexes` are 26.
    let missing = conn
        .command(
            "demo",
            doc! {
                "createIndexes": "never_created",
                "indexes": [{"key": {"a": 1i32}, "name": "a_1"}],
            },
        )
        .await;
    assert_eq!(missing.get_i32("code").expect("code"), 26, "{missing:?}");
    let missing = conn
        .command("demo", doc! {"listIndexes": "never_created"})
        .await;
    assert_eq!(missing.get_i32("code").expect("code"), 26, "{missing:?}");

    // `create` lifecycle: existing → 48.
    let existing = conn
        .command("demo", doc! {"create": "dropped"})
        .await;
    assert_eq!(existing.get_i32("code").expect("code"), 48, "{existing:?}");

    // Reserved `__mdb.` collection name in a normal database → 73.
    let reserved = conn
        .command("demo", doc! {"create": "__mdb.sidecar"})
        .await;
    assert_eq!(reserved.get_i32("code").expect("code"), 73, "{reserved:?}");

    // A principal bound to a `__mdb.` database gets `InvalidNamespace` for the
    // database name rather than `unauthorized`.
    let reserved_lab = MongoLab::start_with_auth(
        spacestorage_handler_mongodb::MongoDbAuth::bootstrap(
            "demo",
            "demo",
            &["__mdb.app", "admin"],
        ),
    )
    .await;
    let mut reserved_conn = reserved_lab.connect().await;
    reserved_conn.authenticate("demo", "demo", "admin").await;
    let reserved = reserved_conn
        .command("__mdb.app", doc! {"create": "things"})
        .await;
    assert_eq!(reserved.get_i32("code").expect("code"), 73, "{reserved:?}");
    assert_eq!(reserved.get_f64("ok").expect("ok"), 0.0);
}
