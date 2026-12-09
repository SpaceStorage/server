//! `025` T158g gate: `spacestorage_max_result_rows` enforcement at the executor
//! boundary (`FR-CH-240/241/256`).
//!
//! A result larger than the declared cap is refused by name (`241`,
//! `max_result_rows`, observed and limit) and never silently truncated; the
//! boundary is inclusive, `0` is documented as unbounded, and the effective limit
//! is visible in `system.settings`.

mod support;

use support::ch;

use spacestorage_columnar::system;
use spacestorage_query::clickhouse_settings::{MAX_RESULT_ROWS, READ_CONSISTENCY};
use spacestorage_query::columnar_ir::{ColumnarTableInfo, SystemTable};
use spacestorage_query::relational::{LiteralValue, RelationalPlan};
use spacestorage_query::ExecError;

fn plan(sql: &str, descriptor: &ColumnarTableInfo) -> RelationalPlan {
    ch::plan_for(sql, descriptor, "default", "default").unwrap()
}

async fn fixture() -> (
    std::sync::Arc<spacestorage_columnar::engine::ColumnarEngine>,
    tempfile::TempDir,
    ColumnarTableInfo,
) {
    let (engine, dir) = ch::open_engine().await;
    let create = "CREATE TABLE t (id UInt64) ENGINE = MergeTree() ORDER BY id";
    ch::run(&engine, plan(create, &ch::stub("t"))).await.unwrap();
    let descriptor = engine
        .catalog()
        .lookup("default", Some("default"), "t")
        .unwrap();
    ch::run(
        &engine,
        plan("INSERT INTO t VALUES (1), (2), (3), (4), (5)", &descriptor),
    )
    .await
    .unwrap();
    (engine, dir, descriptor)
}

/// Assert the `241` refusal names the limit and both the observed and declared
/// row counts; a capped result must never come back truncated.
fn assert_capped(error: ExecError, observed: u64, limit: u64) {
    let ExecError::Msg(message) = error else {
        panic!("expected a named 241 refusal, got {error:?}");
    };
    assert!(
        message.contains("clickhouse_code=241"),
        "not 241: {message}"
    );
    assert!(
        message.contains("name=memory_limit_exceeded"),
        "wrong name: {message}"
    );
    assert!(
        message.contains("what:max_result_rows"),
        "does not name max_result_rows: {message}"
    );
    assert!(
        message.contains(&format!("observed:{observed}")),
        "does not report observed {observed}: {message}"
    );
    assert!(
        message.contains(&format!("limit:{limit}")),
        "does not report limit {limit}: {message}"
    );
}

/// T158g: a five-row result over a cap of four is a named `241`, not a
/// truncated four-row result.
#[tokio::test]
async fn result_over_the_cap_refuses_rather_than_truncating() {
    let (engine, _dir, descriptor) = fixture().await;
    let sql = "SELECT id FROM t SETTINGS spacestorage_max_result_rows = 4";
    let error = ch::run(&engine, plan(sql, &descriptor)).await.unwrap_err();
    assert_capped(error, 5, 4);
}

/// T158g: the cap is inclusive and `0` is documented as unbounded.
#[tokio::test]
async fn equal_cap_succeeds_and_zero_is_unbounded() {
    let (engine, _dir, descriptor) = fixture().await;
    for sql in [
        "SELECT id FROM t SETTINGS spacestorage_max_result_rows = 5",
        "SELECT id FROM t SETTINGS spacestorage_max_result_rows = 0",
        // No setting at all stays under the documented default.
        "SELECT id FROM t",
    ] {
        let result = ch::run(&engine, plan(sql, &descriptor)).await.unwrap();
        assert_eq!(result.rows, 5, "{sql}");
        assert_eq!(ch::result_rows(&result).len(), 5, "{sql}");
    }
}

/// T158g: an out-of-range value is refused by the front end (`36`) and never
/// clamped into an effective setting.
#[tokio::test]
async fn out_of_range_result_limit_is_refused() {
    let (_engine, _dir, descriptor) = fixture().await;
    for sql in [
        "SELECT id FROM t SETTINGS spacestorage_max_result_rows = -1",
        "SELECT id FROM t SETTINGS spacestorage_max_result_rows = 18446744073709551616",
    ] {
        let error = ch::plan_for(sql, &descriptor, "default", "default").unwrap_err();
        assert_eq!(error.code, 36, "{sql}: {error}");
        assert!(
            error
                .message
                .to_ascii_lowercase()
                .contains("spacestorage_max_result_rows"),
            "{sql}: {error}"
        );
    }
}

/// T158g/FR-CH-256: the limit is documented and visible in `system.settings`;
/// the effective (possibly `SET`/`SETTINGS`) value and `changed` flag are what
/// the executor will enforce.
#[tokio::test]
async fn system_settings_show_the_documented_and_effective_limit() {
    let (engine, _dir, _descriptor) = fixture().await;
    let sql = "SELECT name, value, changed, min, max, type FROM system.settings";
    let descriptor = system::descriptor(SystemTable::Settings);

    let find = |rows: &[Vec<LiteralValue>], setting: &str| {
        rows.iter()
            .find(|row| matches!(&row[0], LiteralValue::String(name) if name == setting))
            .cloned()
            .unwrap_or_else(|| panic!("system.settings has no {setting} row: {rows:?}"))
    };
    let text = |row: &[LiteralValue], position: usize| match &row[position] {
        LiteralValue::String(value) => value.clone(),
        other => panic!("cell {position} is not a String: {other:?}"),
    };

    // Documented default: the knob is real, typed, bounded and not "changed".
    let result = ch::run(
        &engine,
        ch::plan_for(sql, &descriptor, "default", "system").unwrap(),
    )
    .await
    .unwrap();
    let rows = ch::result_rows(&result);
    let row = find(&rows, MAX_RESULT_ROWS);
    assert_eq!(text(&row, 1), "1000000");
    assert_eq!(row[2], LiteralValue::UInt(0));
    assert_eq!(text(&row, 3), "0");
    assert_eq!(text(&row, 4), "18446744073709551615");
    assert_eq!(text(&row, 5), "UInt64");
    assert!(rows.iter().any(|row| matches!(
        &row[0],
        LiteralValue::String(name) if name == READ_CONSISTENCY
    )));

    // The effective map (what a session/statement would carry) is what
    // `system.settings` reports, with `changed = 1`. The limit must be large
    // enough for `system.settings` itself to be returned: the per-statement
    // limit is enforced on this very result (T262).
    let mut effective = ch::plan_for(sql, &descriptor, "default", "system").unwrap();
    effective.settings.insert(MAX_RESULT_ROWS.into(), "64".into());
    let result = ch::run(&engine, effective).await.unwrap();
    let rows = ch::result_rows(&result);
    let row = find(&rows, MAX_RESULT_ROWS);
    assert_eq!(text(&row, 1), "64");
    assert_eq!(row[2], LiteralValue::UInt(1));
}
