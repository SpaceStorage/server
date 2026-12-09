//! `025` T169 gate: one shared type parser for every surface, and the exact
//! ClickHouse spelling of every W3 type.
//!
//! The grammar is exercised through the real `CREATE TABLE` binder, which is the
//! same `parser::types` production `CAST`, `ARRAY JOIN`, format headers and
//! native type names use. A refused type is a named `48`, never a silent
//! `String`.

mod support;

use support::ch;

use spacestorage_chsql::sema::BoundKind;
use spacestorage_query::columnar_ir::ColumnarTableInfo;
use spacestorage_types::ValueDomain;
use std::sync::Arc;

fn create(sql: &str) -> ColumnarTableInfo {
    let parsed = spacestorage_chsql::parse(sql).expect(sql);
    let bound = spacestorage_chsql::sema::bind(&parsed, &ch::stub("t"), "default", "default")
        .unwrap_or_else(|error| panic!("{sql}: {error}"));
    match bound.kind {
        BoundKind::CreateTable { info, .. } => info,
        other => panic!("{sql} bound to {other:?}, not CREATE TABLE"),
    }
}

fn domain_of(type_text: &str) -> ValueDomain {
    let info = create(&format!(
        "CREATE TABLE t (id UInt64, c {type_text}) ENGINE = MergeTree() ORDER BY id"
    ));
    info.columns[1].domain.clone()
}

fn canonical(type_text: &str, expected: &str) {
    let domain = domain_of(type_text);
    assert_eq!(
        domain.clickhouse_type_name(),
        expected,
        "{type_text} canonical spelling"
    );
}

/// T169: every W3 scalar and parameterised type parses and reports the exact
/// ClickHouse spelling.
#[test]
fn every_w3_type_parses_to_the_exact_clickhouse_spelling() {
    for (parsed, expected) in [
        ("UInt8", "UInt8"),
        ("UInt16", "UInt16"),
        ("UInt32", "UInt32"),
        ("UInt64", "UInt64"),
        ("UInt128", "UInt128"),
        ("UInt256", "UInt256"),
        ("Int8", "Int8"),
        ("Int16", "Int16"),
        ("Int32", "Int32"),
        ("Int64", "Int64"),
        ("Int128", "Int128"),
        ("Int256", "Int256"),
        ("Float32", "Float32"),
        ("Float64", "Float64"),
        ("Bool", "Bool"),
        ("Boolean", "Bool"),
        ("String", "String"),
        ("UUID", "UUID"),
        ("Date", "Date"),
        ("Date32", "Date32"),
        ("DateTime", "DateTime"),
        ("DateTime64(3)", "DateTime64(3)"),
        ("DateTime64(6, '+03:00')", "DateTime64(6, '+03:00')"),
        ("DateTime64(0, 'UTC')", "DateTime64(0, 'UTC')"),
        ("Decimal(18, 4)", "Decimal(18, 4)"),
        ("Decimal32(4)", "Decimal(9, 4)"),
        ("Decimal64(2)", "Decimal(18, 2)"),
        ("Decimal128(0)", "Decimal(38, 0)"),
        ("Decimal256(4)", "Decimal(76, 4)"),
        ("FixedString(7)", "FixedString(7)"),
        ("Enum8('a' = 1, 'b' = 2)", "Enum8('a' = 1, 'b' = 2)"),
        ("Enum16('x' = -300, 'y' = 300)", "Enum16('x' = -300, 'y' = 300)"),
        ("IPv4", "IPv4"),
        ("IPv6", "IPv6"),
        ("Point", "Point"),
        ("Ring", "Ring"),
        ("Polygon", "Polygon"),
        ("MultiPolygon", "MultiPolygon"),
        // `T164`/`T165`: wrappers are part of the one shared type tree and keep
        // their exact ClickHouse spelling, including nesting.
        ("Nullable(UInt64)", "Nullable(UInt64)"),
        ("LowCardinality(String)", "LowCardinality(String)"),
        (
            "Nullable(LowCardinality(String))",
            "Nullable(LowCardinality(String))",
        ),
        (
            "LowCardinality(Nullable(String))",
            "Nullable(LowCardinality(String))",
        ),
        (
            "Nullable(Decimal(18, 4))",
            "Nullable(Decimal(18, 4))",
        ),
    ] {
        canonical(parsed, expected);
    }
}

/// `T164`/`T165`: the wrappers produce the additive `ValueDomain` variants, and
/// `LowCardinality(Nullable(T))` normalises so `Nullable` is always outermost.
#[test]
fn nullable_and_low_cardinality_wrap_the_inner_domain() {
    assert_eq!(
        domain_of("Nullable(UInt64)"),
        ValueDomain::Nullable {
            inner: Box::new(ValueDomain::Uint64)
        }
    );
    let low_cardinality = domain_of("LowCardinality(String)");
    let ValueDomain::LowCardinality {
        inner,
        max_dictionary,
    } = low_cardinality
    else {
        panic!("expected LowCardinality, got {low_cardinality:?}");
    };
    assert_eq!(*inner, ValueDomain::Utf8);
    assert_eq!(max_dictionary, spacestorage_types::DEFAULT_LOW_CARDINALITY_MAX_DICTIONARY);
    assert!(matches!(
        domain_of("LowCardinality(Nullable(String))"),
        ValueDomain::Nullable { inner } if matches!(*inner, ValueDomain::LowCardinality { .. })
    ));
}

/// `T164`: a nullable key is refused by name, because there is no
/// `allow_nullable_key` opt-in.
#[test]
fn nullable_order_by_and_primary_key_are_refused_by_name() {
    let order = ch::refusal_of(
        "CREATE TABLE t (a Nullable(UInt64)) ENGINE = MergeTree() ORDER BY a",
    );
    assert_eq!(order.code, 36, "{order}");
    assert!(
        order.message.to_ascii_lowercase().contains("nullable"),
        "{order}"
    );
    let primary = ch::refusal_of(
        "CREATE TABLE t (a UInt64, b Nullable(UInt64)) ENGINE = MergeTree() ORDER BY a PRIMARY KEY b",
    );
    assert_eq!(primary.code, 36, "{primary}");
    assert!(
        primary.message.to_ascii_lowercase().contains("nullable")
            || primary.message.to_ascii_lowercase().contains("primary key"),
        "{primary}"
    );
}

/// T169: `Decimal32/64/128/256` are the documented aliases of the corresponding
/// precision, and `Decimal(P, S)` carries both parameters.
#[test]
fn decimal_aliases_carry_the_documented_precision() {
    assert_eq!(
        domain_of("Decimal32(4)"),
        ValueDomain::Decimal {
            precision: 9,
            scale: 4
        }
    );
    assert_eq!(
        domain_of("Decimal64(2)"),
        ValueDomain::Decimal {
            precision: 18,
            scale: 2
        }
    );
    assert_eq!(
        domain_of("Decimal128(0)"),
        ValueDomain::Decimal {
            precision: 38,
            scale: 0
        }
    );
    assert_eq!(
        domain_of("Decimal256(4)"),
        ValueDomain::Decimal {
            precision: 76,
            scale: 4
        }
    );
}

/// T169: `Enum` preserves the declared name/value pairs and validates the range.
#[test]
fn enum_parses_declared_pairs_and_auto_numbers() {
    let domain = domain_of("Enum8('a' = 1, 'b' = 2)");
    let ValueDomain::Enum8 { mapping } = domain else {
        panic!("expected Enum8, got {domain:?}");
    };
    assert_eq!(mapping.value_for("a"), Some(1));
    assert_eq!(mapping.value_for("b"), Some(2));
    assert_eq!(mapping.name_for(1), Some("a"));

    let auto = domain_of("Enum16('x', 'y')");
    let ValueDomain::Enum16 { mapping } = auto else {
        panic!("expected Enum16, got {auto:?}");
    };
    assert_eq!(mapping.value_for("x"), Some(1));
    assert_eq!(mapping.value_for("y"), Some(2));
}

/// T169: the timezone is validated by the shared parser; a named IANA zone is
/// refused by name (FR-CH-043/171).
#[test]
fn named_timezone_is_refused_by_the_shared_parser() {
    let error = ch::assert_refusal(
        "CREATE TABLE t (c DateTime64(3, 'Europe/Moscow')) ENGINE = MergeTree() ORDER BY c",
        36,
        "Europe/Moscow",
    );
    assert!(error.message.contains("time zone"), "{}", error.message);
}

/// T169: types outside the shared inventory are refused `48`, naming the type,
/// so they are never silently stored as `String`. `025` T167/T168 implement
/// `JSON`, `Variant`, `Dynamic` and the aggregate-state types; those keep their
/// dedicated gates, so only genuinely out-of-scope names stay here.
#[test]
fn out_of_scope_types_are_refused_by_name() {
    for name in ["Interval", "Nothing", "Object"] {
        let sql = format!("CREATE TABLE t (c {name}) ENGINE = MergeTree() ORDER BY c");
        let error = ch::refusal_of(&sql);
        assert_eq!(error.code, 48, "{name}: {error}");
        assert!(
            error.name == "NOT_IMPLEMENTED",
            "{name}: unexpected symbolic name {}",
            error.name
        );
        let type_word = name.split('(').next().unwrap();
        assert!(
            error.message.to_ascii_lowercase().contains(&type_word.to_ascii_lowercase()),
            "{name}: {:?} does not name the type",
            error.message
        );
    }
}

/// T169: `FixedString`, `Decimal` and `DateTime64` argument validation is the
/// shared parser's, with a named error instead of a truncated type.
#[test]
fn invalid_type_arguments_are_named_errors() {
    for (sql, needle) in [
        ("CREATE TABLE t (c FixedString(0)) ENGINE = MergeTree() ORDER BY c", "FixedString"),
        ("CREATE TABLE t (c FixedString(65536)) ENGINE = MergeTree() ORDER BY c", "65535"),
        ("CREATE TABLE t (c Decimal(0, 0)) ENGINE = MergeTree() ORDER BY c", "precision"),
        ("CREATE TABLE t (c Decimal(4, 5)) ENGINE = MergeTree() ORDER BY c", "scale"),
        ("CREATE TABLE t (c Decimal(77, 0)) ENGINE = MergeTree() ORDER BY c", "precision"),
        ("CREATE TABLE t (c DateTime64(10)) ENGINE = MergeTree() ORDER BY c", "precision"),
    ] {
        let error = ch::refusal_of(sql);
        assert_eq!(error.code, 36, "{sql}: {error}");
        assert!(
            error.message.to_ascii_lowercase().contains(&needle.to_ascii_lowercase()),
            "{sql}: {:?} does not mention {needle:?}",
            error.message
        );
    }
}

/// T169: the exact spelling is what a result schema reports, including the
/// parameterised types, because both paths call the one canonical function.
#[test]
fn result_schema_uses_the_same_canonical_spelling() {
    let mapping = spacestorage_types::EnumMapping::new(true, vec![("a".into(), 1)]).unwrap();
    let configured = ValueDomain::Enum8 {
        mapping: Arc::new(mapping),
    };
    assert_eq!(configured.clickhouse_type_name(), "Enum8('a' = 1)");
    assert_eq!(
        ValueDomain::DateTime64 {
            precision: 6,
            timezone: Some(spacestorage_types::FixedTimeZone::parse("+05:30").unwrap()),
        }
        .clickhouse_type_name(),
        "DateTime64(6, '+05:30')"
    );
}
