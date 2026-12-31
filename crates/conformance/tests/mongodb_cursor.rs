//! MongoDB conformance (`026`) — cursors, limits, and the server default
//! deadline (US3: T052–T054).

mod support;

use std::sync::Arc;

use spacestorage_compat::{LimitServices, Limits, SessionCounters};
use spacestorage_handler_mongodb::bson::{Bson, Document, doc};
use spacestorage_handler_mongodb::MongoDbAuth;
use support::mongodb_live::{MongoConn, MongoLab};

fn limits_with(max_result: u64) -> LimitServices {
    LimitServices::with_fixed(
        Arc::new(SessionCounters::new()),
        Limits {
            max_result,
            ..Default::default()
        },
    )
}

async fn authenticated(lab: &MongoLab) -> MongoConn {
    let mut conn = lab.connect().await;
    conn.authenticate("demo", "demo", "admin").await;
    conn
}

fn batch(reply: &Document, field: &str) -> Vec<Document> {
    reply
        .get_document("cursor")
        .unwrap_or_else(|_| panic!("cursor reply expected: {reply:?}"))
        .get_array(field)
        .unwrap_or_else(|_| panic!("{field} expected: {reply:?}"))
        .iter()
        .map(|value| value.as_document().cloned().expect("document batch item"))
        .collect()
}

fn cursor_id(reply: &Document) -> i64 {
    reply
        .get_document("cursor")
        .expect("cursor reply")
        .get_i64("id")
        .expect("cursor.id")
}

fn ids(docs: &[Document]) -> Vec<i32> {
    docs.iter().map(|doc| doc.get_i32("_id").expect("_id")).collect()
}

/// MDB-CUR-001 / FR-MDB-058: sort/skip/limit/projection, `getMore` walking,
/// `killCursors` mid-stream, and `CursorNotFound` for unknown/killed ids.
#[tokio::test]
async fn cursor_walk() {
    let lab = MongoLab::start().await;
    let mut conn = authenticated(&lab).await;
    let documents: Vec<Document> = (1..=10)
        .map(|i| {
            doc! {
                "_id": i,
                "k": (i * 3) % 10,
                "secret": format!("s{i}"),
            }
        })
        .collect();
    let inserted = conn
        .command_with_sequences(
            "demo",
            doc! { "insert": "walk" },
            vec![("documents".to_string(), documents)],
        )
        .await;
    assert_eq!(inserted.get_i32("n").expect("n"), 10, "{inserted:?}");

    // Inclusion projection `{k: 1}` keeps `_id` implicitly.
    let first = conn
        .command(
            "demo",
            doc! {
                "find": "walk",
                "filter": {},
                "sort": {"k": 1i32},
                "skip": 2i64,
                "limit": 6i64,
                "batchSize": 2i32,
                "projection": {"k": 1i32},
            },
        )
        .await;
    assert_eq!(first.get_f64("ok").expect("ok"), 1.0, "{first:?}");
    let mut walked = batch(&first, "firstBatch");
    let mut id = cursor_id(&first);
    assert_ne!(id, 0, "a partial batch leaves a live cursor: {first:?}");

    // Expected order by k: 10,7,4,1,8,5,2,9,6,3 → skip 2, limit 6.
    let expected = vec![4, 1, 8, 5, 2, 9];
    assert_eq!(ids(&walked), expected[..2].to_vec());
    let mut rounds = 0;
    while id != 0 {
        rounds += 1;
        assert!(rounds <= 4, "cursor walk did not terminate");
        let more = conn
            .command("demo", doc! {"getMore": Bson::Int64(id), "collection": "walk", "batchSize": 2i32})
            .await;
        assert_eq!(more.get_f64("ok").expect("ok"), 1.0, "{more:?}");
        let next = batch(&more, "nextBatch");
        assert!(!next.is_empty(), "a live cursor returns a non-empty batch");
        walked.extend(next);
        id = cursor_id(&more);
    }
    assert_eq!(ids(&walked), expected);
    assert_eq!(
        walked.iter().map(|d| d.get_i32("k").unwrap()).collect::<Vec<_>>(),
        (2..=7).collect::<Vec<_>>()
    );
    // Inclusion projection dropped every unlisted field.
    for document in &walked {
        assert_eq!(document.len(), 2, "only _id and k survive: {document:?}");
        assert!(document.contains_key("k"));
        assert!(!document.contains_key("secret"));
    }

    // Exclusion projection keeps everything else.
    let excluded = conn
        .command(
            "demo",
            doc! {"find": "walk", "filter": {}, "limit": 3i64, "projection": {"secret": 0i32}},
        )
        .await;
    let rows = batch(&excluded, "firstBatch");
    assert_eq!(rows.len(), 3, "{excluded:?}");
    for document in rows {
        assert!(document.contains_key("_id"));
        assert!(document.contains_key("k"));
        assert!(!document.contains_key("secret"), "excluded: {document:?}");
    }

    // Kill mid-stream: the id stops working and is named in the error.
    let live = conn
        .command(
            "demo",
            doc! {"find": "walk", "filter": {}, "limit": 8i64, "batchSize": 2i32},
        )
        .await;
    let killed_id = cursor_id(&live);
    assert_ne!(killed_id, 0);
    let killed = conn
        .command(
            "demo",
            doc! {
                "killCursors": "walk",
                "cursors": [Bson::Int64(killed_id)],
            },
        )
        .await;
    assert_eq!(killed.get_f64("ok").expect("ok"), 1.0, "{killed:?}");
    assert_eq!(
        killed.get_array("cursorsKilled").expect("cursorsKilled"),
        &vec![Bson::Int64(killed_id)]
    );
    let after = conn
        .command("demo", doc! {"getMore": Bson::Int64(killed_id), "collection": "walk"})
        .await;
    assert_eq!(after.get_f64("ok").expect("ok"), 0.0, "{after:?}");
    assert_eq!(after.get_i32("code").expect("code"), 43);
    assert!(
        after.get_str("errmsg").expect("errmsg").contains(&killed_id.to_string()),
        "{after:?}"
    );

    // Unknown ids: `getMore` is `CursorNotFound`; `killCursors` is ok.
    let unknown = 9_999_999i64;
    let after = conn
        .command("demo", doc! {"getMore": Bson::Int64(unknown), "collection": "walk"})
        .await;
    assert_eq!(after.get_f64("ok").expect("ok"), 0.0, "{after:?}");
    assert_eq!(after.get_i32("code").expect("code"), 43);
    assert!(
        after.get_str("errmsg").expect("errmsg").contains(&unknown.to_string()),
        "{after:?}"
    );
    let killed = conn
        .command(
            "demo",
            doc! {
                "killCursors": "walk",
                "cursors": [Bson::Int64(unknown)],
            },
        )
        .await;
    assert_eq!(killed.get_f64("ok").expect("ok"), 1.0, "{killed:?}");
    assert_eq!(
        killed.get_array("cursorsKilled").expect("cursorsKilled"),
        &Vec::<Bson>::new()
    );
}

/// MDB-CUR-002 / FR-MDB-045: the built-in default deadline is code 50, and an
/// explicit `maxTimeMS` deadline that is exceeded is also code 50 — never a
/// partial success.
#[tokio::test]
async fn default_timeout() {
    // A zero server default expires on the first deadline check.
    let expired = MongoLab::start_with_timeout(
        MongoDbAuth::bootstrap("demo", "demo", &["demo", "admin"]),
        LimitServices::built_in(),
        std::time::Duration::ZERO,
    )
    .await;
    let mut conn = authenticated(&expired).await;
    let inserted = conn.insert_one("demo", "expired", doc! {"_id": 1i32}).await;
    assert_eq!(inserted.get_i32("n").expect("n"), 1, "{inserted:?}");
    let reply = conn.find_all("demo", "expired").await;
    assert_eq!(reply.get_f64("ok").expect("ok"), 0.0, "{reply:?}");
    assert_eq!(reply.get_i32("code").expect("code"), 50);
    assert!(reply.get_str("errmsg").expect("errmsg").contains("max_time_ms_expired"));
    expired.shutdown();

    // An explicit `maxTimeMS: 1` against a large sort cannot finish in time.
    let lab = MongoLab::start().await;
    let mut conn = authenticated(&lab).await;
    // A generous client deadline on the same data still succeeds.
    for start in (0..20_000).step_by(1000) {
        let documents: Vec<Document> = (start..start + 1000)
            .map(|i| doc! {"_id": i, "k": (i * 7919) % 20_000})
            .collect();
        let inserted = conn
            .command_with_sequences(
                "demo",
                doc! { "insert": "timing" },
                vec![("documents".to_string(), documents)],
            )
            .await;
        assert_eq!(inserted.get_i32("n").expect("n"), 1000, "{inserted:?}");
    }
    let slow = conn
        .command(
            "demo",
            doc! {
                "find": "timing",
                "filter": {},
                "sort": {"k": 1i32},
                "maxTimeMS": 1i32,
            },
        )
        .await;
    assert_eq!(slow.get_f64("ok").expect("ok"), 0.0, "{slow:?}");
    assert_eq!(slow.get_i32("code").expect("code"), 50);
    assert!(slow.get_str("errmsg").expect("errmsg").contains("max_time_ms_expired"));
    assert!(slow.get("cursor").is_none(), "no partial batch: {slow:?}");

    let generous = conn
        .command(
            "demo",
            doc! {
                "find": "timing",
                "filter": {},
                "limit": 1i64,
                "maxTimeMS": 60_000i32,
            },
        )
        .await;
    assert_eq!(generous.get_f64("ok").expect("ok"), 1.0, "{generous:?}");
    assert_eq!(batch(&generous, "firstBatch").len(), 1);
}

/// data-model §6: an oversize result is `limit_exceeded:result` (10335), not a
/// shortened batch plus a cursor.
#[tokio::test]
async fn result_limit_not_truncated() {
    let lab = MongoLab::start_with(
        MongoDbAuth::bootstrap("demo", "demo", &["demo", "admin"]),
        limits_with(64),
    )
    .await;
    let mut conn = authenticated(&lab).await;
    // Each document alone must exceed `max_result` so refusal is keyed to the
    // returned page, not the unseen remainder of the matching set (`031` FR-024).
    let documents: Vec<Document> = (0..3)
        .map(|i| doc! {"_id": i, "text": "x".repeat(96)})
        .collect();
    let inserted = conn
        .command_with_sequences(
            "demo",
            doc! { "insert": "big" },
            vec![("documents".to_string(), documents)],
        )
        .await;
    assert_eq!(inserted.get_i32("n").expect("n"), 3, "{inserted:?}");

    let reply = conn
        .command(
            "demo",
            doc! {"find": "big", "filter": {}, "batchSize": 1i32},
        )
        .await;
    assert_eq!(reply.get_f64("ok").expect("ok"), 0.0, "{reply:?}");
    assert_eq!(reply.get_i32("code").expect("code"), 10335);
    assert!(
        reply.get_str("errmsg").expect("errmsg").contains("limit_exceeded:result"),
        "{reply:?}"
    );
    assert!(
        reply.get("cursor").is_none(),
        "an oversize result must not return a truncated batch: {reply:?}"
    );
}
