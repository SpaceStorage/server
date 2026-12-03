//! End-to-end CQL execution against a real engine instance: schema changes,
//! writes, reads, LWT, collections, counters, batches and durability.

use std::collections::BTreeMap;
use std::sync::Arc;

use spacestorage_handler_cassandra::engine::{CassandraEngine, EngineConfig, EngineSession};
use spacestorage_handler_cassandra::exec::{ExecResult, SelectOptions};
use spacestorage_handler_cassandra::parser;
use spacestorage_types::CqlValue;

struct Harness {
    engine: Arc<CassandraEngine>,
    session: EngineSession,
    _dir: tempfile::TempDir,
}

impl Harness {
    async fn new() -> Self {
        let dir = tempfile::tempdir().unwrap();
        let engine = CassandraEngine::open(EngineConfig::new(dir.path()))
            .await
            .unwrap();
        let mut session = EngineSession::new("");
        exec(&engine, &mut session, "CREATE KEYSPACE ks WITH replication = {'class': 'SimpleStrategy', 'replication_factor': 1}").await;
        exec(&engine, &mut session, "USE ks").await;
        Self {
            engine,
            session,
            _dir: dir,
        }
    }

    async fn run(&mut self, cql: &str) -> ExecResult {
        exec(&self.engine, &mut self.session, cql).await
    }
}

async fn exec(
    engine: &Arc<CassandraEngine>,
    session: &mut EngineSession,
    cql: &str,
) -> ExecResult {
    let statement = parser::parse(cql).unwrap_or_else(|e| panic!("parse {cql}: {e}"));
    engine
        .execute(session, &statement, &[], &SelectOptions::default())
        .await
        .unwrap_or_else(|e| panic!("execute {cql}: {e}"))
}

type DecodedRow = BTreeMap<String, Option<CqlValue>>;

fn decode(result: ExecResult) -> Vec<DecodedRow> {
    let ExecResult::Rows(rows) = result else {
        panic!("expected rows, got {result:?}");
    };
    rows.rows
        .into_iter()
        .map(|values| {
            rows.columns
                .iter()
                .zip(values)
                .map(|(column, value)| {
                    let decoded =
                        CqlValue::decode(&column.ty, value.as_deref()).unwrap_or(None);
                    (column.name.clone(), decoded)
                })
                .collect()
        })
        .collect()
}

fn text(value: &str) -> Option<CqlValue> {
    Some(CqlValue::Text(value.into()))
}

#[tokio::test]
async fn insert_select_update_delete_roundtrip() {
    let mut h = Harness::new().await;
    h.run(
        "CREATE TABLE users (tenant text, id int, name text, age int, PRIMARY KEY (tenant, id))",
    )
    .await;
    h.run("INSERT INTO users (tenant, id, name, age) VALUES ('a', 1, 'alice', 30)")
        .await;
    h.run("INSERT INTO users (tenant, id, name, age) VALUES ('a', 2, 'bob', 25)")
        .await;
    h.run("INSERT INTO users (tenant, id, name, age) VALUES ('b', 1, 'carol', 40)")
        .await;

    let all = decode(h.run("SELECT tenant, id, name, age FROM users").await);
    assert_eq!(all.len(), 3);

    let one = decode(
        h.run("SELECT name, age FROM users WHERE tenant = 'a' AND id = 2")
            .await,
    );
    assert_eq!(one.len(), 1);
    assert_eq!(one[0].get("name"), Some(&text("bob")));
    assert_eq!(one[0].get("age"), Some(&Some(CqlValue::Int(25))));

    h.run("UPDATE users SET age = 26, name = 'robert' WHERE tenant = 'a' AND id = 2")
        .await;
    let updated = decode(
        h.run("SELECT name, age FROM users WHERE tenant = 'a' AND id = 2")
            .await,
    );
    assert_eq!(updated[0].get("name"), Some(&text("robert")));
    assert_eq!(updated[0].get("age"), Some(&Some(CqlValue::Int(26))));

    h.run("DELETE FROM users WHERE tenant = 'a' AND id = 1").await;
    let remaining = decode(h.run("SELECT id FROM users WHERE tenant = 'a'").await);
    assert_eq!(remaining.len(), 1);
    assert_eq!(remaining[0].get("id"), Some(&Some(CqlValue::Int(2))));

    // Deleting a column leaves the row but clears the value.
    h.run("DELETE age FROM users WHERE tenant = 'a' AND id = 2").await;
    let row = decode(h.run("SELECT name, age FROM users WHERE tenant = 'a' AND id = 2").await);
    assert_eq!(row.len(), 1);
    assert_eq!(row[0].get("age"), Some(&None));
    assert_eq!(row[0].get("name"), Some(&text("robert")));

    // Whole-partition delete.
    h.run("DELETE FROM users WHERE tenant = 'a'").await;
    assert!(decode(h.run("SELECT id FROM users WHERE tenant = 'a'").await).is_empty());
}

#[tokio::test]
async fn lwt_insert_if_not_exists_and_update_if() {
    let mut h = Harness::new().await;
    h.run("CREATE TABLE accounts (id int PRIMARY KEY, balance int)")
        .await;

    let first = decode(h.run("INSERT INTO accounts (id, balance) VALUES (1, 100) IF NOT EXISTS").await);
    assert_eq!(first.len(), 1);
    assert_eq!(
        first[0].get("[applied]"),
        Some(&Some(CqlValue::Boolean(true)))
    );

    let second =
        decode(h.run("INSERT INTO accounts (id, balance) VALUES (1, 999) IF NOT EXISTS").await);
    assert_eq!(
        second[0].get("[applied]"),
        Some(&Some(CqlValue::Boolean(false)))
    );
    assert_eq!(
        second[0].get("balance"),
        Some(&Some(CqlValue::Int(100)))
    );

    let failed = decode(
        h.run("UPDATE accounts SET balance = 50 WHERE id = 1 IF balance = 1").await,
    );
    assert_eq!(
        failed[0].get("[applied]"),
        Some(&Some(CqlValue::Boolean(false)))
    );

    let applied = decode(
        h.run("UPDATE accounts SET balance = 50 WHERE id = 1 IF balance = 100").await,
    );
    assert_eq!(
        applied[0].get("[applied]"),
        Some(&Some(CqlValue::Boolean(true)))
    );
    let row = decode(h.run("SELECT balance FROM accounts WHERE id = 1").await);
    assert_eq!(row[0].get("balance"), Some(&Some(CqlValue::Int(50))));
}

#[tokio::test]
async fn collections_udt_and_counters() {
    let mut h = Harness::new().await;
    h.run(
        "CREATE TYPE profile (nick text, score int)",
    )
    .await;
    h.run(
        "CREATE TABLE docs (id int PRIMARY KEY, tags set<text>, props map<text, int>, items list<int>, owner frozen<profile>)",
    )
    .await;

    h.run(
        "INSERT INTO docs (id, tags, props, items) VALUES (1, {'a', 'b'}, {'x': 1}, [1, 2])",
    )
    .await;
    let row = decode(h.run("SELECT tags, props, items FROM docs WHERE id = 1").await);
    assert_eq!(
        row[0].get("tags"),
        Some(&Some(CqlValue::Set(vec![
            CqlValue::Text("a".into()),
            CqlValue::Text("b".into())
        ])))
    );
    assert_eq!(
        row[0].get("props"),
        Some(&Some(CqlValue::Map(vec![(
            CqlValue::Text("x".into()),
            CqlValue::Int(1)
        )])))
    );

    h.run("UPDATE docs SET tags = tags + {'c'} WHERE id = 1").await;
    h.run("UPDATE docs SET props['y'] = 2 WHERE id = 1").await;
    h.run("UPDATE docs SET items = items + [3] WHERE id = 1").await;
    h.run("UPDATE docs SET owner = {nick: 'neo', score: 7} WHERE id = 1").await;

    let row = decode(h.run("SELECT tags, props, items, owner FROM docs WHERE id = 1").await);
    let Some(Some(CqlValue::Set(tags))) = row[0].get("tags") else {
        panic!("tags missing: {:?}", row[0].get("tags"));
    };
    assert_eq!(tags.len(), 3);
    let Some(Some(CqlValue::Map(props))) = row[0].get("props") else {
        panic!("props missing");
    };
    assert!(props.contains(&(CqlValue::Text("y".into()), CqlValue::Int(2))));
    let Some(Some(CqlValue::List(items))) = row[0].get("items") else {
        panic!("items missing");
    };
    assert_eq!(items.len(), 3);
    let Some(Some(CqlValue::Udt(owner))) = row[0].get("owner") else {
        panic!("owner missing");
    };
    assert_eq!(owner[0].1, text("neo"));

    h.run("CREATE TABLE counters (id int PRIMARY KEY, hits counter)").await;
    h.run("UPDATE counters SET hits = hits + 5 WHERE id = 1").await;
    h.run("UPDATE counters SET hits = hits - 2 WHERE id = 1").await;
    let row = decode(h.run("SELECT hits FROM counters WHERE id = 1").await);
    assert_eq!(row[0].get("hits"), Some(&Some(CqlValue::Counter(3))));
}

#[tokio::test]
async fn batch_static_columns_and_paging_shape() {
    let mut h = Harness::new().await;
    h.run(
        "CREATE TABLE events (tenant text, id int, kind text, note text, PRIMARY KEY (tenant, id))",
    )
    .await;

    h.run(
        "BEGIN BATCH \
         INSERT INTO events (tenant, id, kind, note) VALUES ('t', 1, 'a', 'one'); \
         INSERT INTO events (tenant, id, kind, note) VALUES ('t', 2, 'b', 'two'); \
         APPLY BATCH",
    )
    .await;
    assert_eq!(decode(h.run("SELECT id FROM events WHERE tenant = 't'").await).len(), 2);

    h.run(
        "CREATE TABLE metrics (tenant text, bucket int, kind text static, value int, PRIMARY KEY (tenant, bucket))",
    )
    .await;
    h.run("INSERT INTO metrics (tenant, bucket, kind, value) VALUES ('t', 1, 'cpu', 10)")
        .await;
    h.run("INSERT INTO metrics (tenant, bucket, value) VALUES ('t', 2, 20)")
        .await;
    let rows = decode(h.run("SELECT bucket, kind, value FROM metrics WHERE tenant = 't'").await);
    assert_eq!(rows.len(), 2);
    for row in rows {
        assert_eq!(row.get("kind"), Some(&text("cpu")));
    }
}

#[tokio::test]
async fn writes_survive_restart() {
    let dir = tempfile::tempdir().unwrap();
    {
        let engine = CassandraEngine::open(EngineConfig::new(dir.path()))
            .await
            .unwrap();
        let mut session = EngineSession::new("");
        exec(&engine, &mut session, "CREATE KEYSPACE ks WITH replication = {'class': 'SimpleStrategy', 'replication_factor': 1}").await;
        exec(&engine, &mut session, "USE ks").await;
        exec(
            &engine,
            &mut session,
            "CREATE TABLE t (k text PRIMARY KEY, v int)",
        )
        .await;
        exec(&engine, &mut session, "INSERT INTO t (k, v) VALUES ('a', 1)").await;
        engine.flush_table("ks", "t").unwrap();
    }
    let engine = CassandraEngine::open(EngineConfig::new(dir.path()))
        .await
        .unwrap();
    let mut session = EngineSession::new("ks");
    let rows = decode(exec(&engine, &mut session, "SELECT v FROM t WHERE k = 'a'").await);
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0].get("v"), Some(&Some(CqlValue::Int(1))));
}

#[tokio::test]
async fn lagging_event_reader_gets_lagged_and_keeps_receiving() {
    use spacestorage_handler_cassandra::events::{ServerEvent, TopologyChange};
    use tokio::sync::broadcast::error::RecvError;

    // This pins the bus contract only. The connection-level `Lagged` arm in
    // `handler.rs::serve_engine` is not claimed here: a broadcast receiver that
    // falls behind is what the bus guarantees, not what a socket test can force.
    let h = Harness::new().await;
    let mut lagging = h.engine.subscribe_events();

    // The bus has 128 slots; emit more than that before the first receive.
    for _ in 0..200 {
        h.engine.emit_event(ServerEvent::Topology {
            change: TopologyChange::NewNode,
            address: "127.0.0.1".parse().expect("ip"),
        });
    }

    match lagging.recv().await {
        Err(RecvError::Lagged(_)) => {}
        other => panic!("expected Lagged, got {other:?}"),
    }
    // No further writes: the receiver catches up to the oldest retained slot.
    assert!(
        lagging.recv().await.is_ok(),
        "the subscriber keeps receiving after a lag"
    );
}
