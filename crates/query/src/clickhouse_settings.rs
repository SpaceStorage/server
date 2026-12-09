//! The documented ClickHouse session/statement settings (`025` FR-CH-019/256).
//!
//! This module is the one place a setting's name, default, range and visible
//! `system.settings` row are defined. `chsql` validates names/values, the
//! columnar executor enforces the limits it owns, the handler seeds a session's
//! map, and `system.settings`/`SHOW SETTINGS` render the same rows here. A
//! limit that is not enforced is not listed, so `system.settings` never
//! advertises a knob that does nothing.

use std::collections::BTreeMap;

use spacestorage_types::ValueDomain;

use crate::admission::{
    DEFAULT_MAX_CONCURRENT_PER_NODE, DEFAULT_MAX_CONCURRENT_PER_NAMESPACE, DEFAULT_MAX_MEMORY,
};
use crate::relational::LiteralValue;

/// The maximum number of rows one result may return before a named `241`
/// refusal. `0` means "no declared limit" and is documented as such.
pub const MAX_RESULT_ROWS: &str = "spacestorage_max_result_rows";
/// Connection/session read consistency (`local`, `quorum`, `current_replica`).
pub const READ_CONSISTENCY: &str = "spacestorage_read_consistency";
/// Cost-based join reorder switch (`1` on, `0` off), `FR-CH-031`.
pub const OPTIMIZE_JOIN_ORDER: &str = "spacestorage_optimize_join_order";
/// Granule size in rows (`index_granularity`); the part writer reads it.
pub const INDEX_GRANULARITY: &str = "index_granularity";
/// The default granule size, shared by the engine config and `system.settings`.
pub const DEFAULT_INDEX_GRANULARITY: u32 = 8192;
/// Concurrent-query cap for the node (`202` refusal).
pub const MAX_CONCURRENT_QUERIES: &str = "spacestorage_max_concurrent_queries";
/// Concurrent-query cap per namespace (`202` refusal).
pub const MAX_CONCURRENT_QUERIES_PER_NAMESPACE: &str =
    "spacestorage_max_concurrent_queries_per_namespace";
/// Admitted query-memory ceiling in bytes (`241` refusal).
pub const MAX_MEMORY_BYTES: &str = "spacestorage_max_memory_bytes";
/// The default result-row cap when neither the session nor the statement sets one.
pub const DEFAULT_MAX_RESULT_ROWS: u64 = 1_000_000;
/// Declared `Array`/`Tuple`/`Map`/`Nested` nesting bound (`FR-CH-049–052/256`).
/// The DDL depth check reads `spacestorage_types::MAX_COMPOSITE_TYPE_DEPTH`.
pub const MAX_COMPOSITE_TYPE_DEPTH: &str = "spacestorage_max_composite_type_depth";
/// Documented `JSON` dynamic-path budget default (`FR-CH-053/172`). The DDL may
/// declare its own; the write path enforces the declared number.
pub const JSON_MAX_DYNAMIC_PATHS: &str = "spacestorage_json_max_dynamic_paths";
/// Documented `JSON` dynamic-type budget default (`FR-CH-053/172`).
pub const JSON_MAX_DYNAMIC_TYPES: &str = "spacestorage_json_max_dynamic_types";
/// Documented `JSON` dynamic-depth budget default (`FR-CH-053/172`).
pub const JSON_MAX_DYNAMIC_DEPTH: &str = "spacestorage_json_max_dynamic_depth";
/// Documented `Variant` alternative-count cap (`FR-CH-053`).
pub const VARIANT_MAX_TYPES: &str = "spacestorage_variant_max_types";
/// Documented default `Dynamic` type-count bound (`FR-CH-053`).
pub const DYNAMIC_MAX_TYPES: &str = "spacestorage_dynamic_max_types";
/// Row cap for a safe table function (`FR-CH-180`): `numbers`, `numbers_mt`,
/// `values`, `generateRandom`. Crossing it refuses `241` before a row is built.
pub const MAX_TABLE_FUNCTION_ROWS: &str = "spacestorage_max_table_function_rows";
/// The default `numbers`/`generateRandom` row cap.
pub const DEFAULT_MAX_TABLE_FUNCTION_ROWS: u64 = 10_000_000;
/// `025` W4 `FR-CH-127`: how many durable replica acks a shard insert needs
/// before the coordinator may report success. `1` is the W1 durable local ack
/// and the only satisfiable value before `T183` adds replicas; a value above the
/// ready replica count is `159`, never a silent downgrade.
pub const INSERT_QUORUM: &str = "spacestorage_insert_quorum";
/// The documented default insert quorum: one durable local ack per shard.
pub const DEFAULT_INSERT_QUORUM: u64 = 1;
/// `025` W4 `FR-CH-131`: opt in to an explicitly marked partial result when a
/// shard is unavailable. `0` (default) fails the whole statement.
pub const SKIP_UNAVAILABLE_SHARDS: &str = "spacestorage_skip_unavailable_shards";
/// The declared failed-shard budget for an opt-in partial result; exceeding it
/// is a named `159`, never an unmarked answer.
pub const MAX_UNAVAILABLE_SHARDS: &str = "spacestorage_max_unavailable_shards";
/// The documented partial-shard budget default.
pub const DEFAULT_MAX_UNAVAILABLE_SHARDS: u64 = 1;
/// `025` W4 `FR-CH-129`: how long the coordinator waits for one shard before
/// cancelling it and (for a read) trying the next replica.
pub const DISTRIBUTED_SHARD_TIMEOUT_MS: &str = "spacestorage_distributed_shard_timeout_ms";
/// The documented shard timeout default.
pub const DEFAULT_DISTRIBUTED_SHARD_TIMEOUT_MS: u64 = 30_000;
/// `025` W4 `FR-CH-130`: how many additional ready replicas a read may try.
pub const DISTRIBUTED_READ_RETRIES: &str = "spacestorage_distributed_read_retries";
/// The documented read-retry default (one alternate replica).
pub const DEFAULT_DISTRIBUTED_READ_RETRIES: u64 = 1;
/// `025` W4 `FR-CH-137`: the most shard fragments one coordinator may keep in
/// flight at once. The bound is what stops one slow shard from exhausting the
/// coordinator's memory with buffered shard results.
pub const DISTRIBUTED_MAX_IN_FLIGHT_SHARDS: &str =
    "spacestorage_distributed_max_in_flight_shards";
/// The documented in-flight shard bound default.
pub const DEFAULT_DISTRIBUTED_MAX_IN_FLIGHT_SHARDS: u64 = 8;

/// `025` W4 `FR-CH-148`: how long a `quorum` read waits for this replica to
/// reach the group's committed position before refusing `159`. Never a
/// downgrade: on expiry the statement fails by name.
pub const READ_CONSISTENCY_TIMEOUT_MS: &str = "spacestorage_read_consistency_timeout_ms";
/// The documented quorum-read wait default.
pub const DEFAULT_READ_CONSISTENCY_TIMEOUT_MS: u64 = 3_000;

/// A documented default. Numeric limits take the same constant the enforcing
/// path reads, so `system.settings` cannot drift from admission.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SettingDefault {
    Text(&'static str),
    UInt(u64),
}

impl SettingDefault {
    /// The default as the text `system.settings` renders.
    pub fn text(self) -> String {
        match self {
            Self::Text(value) => value.to_string(),
            Self::UInt(value) => value.to_string(),
        }
    }
}

/// One documented setting, with the columns `system.settings` exposes.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SettingSpec {
    pub name: &'static str,
    /// ClickHouse type spelling (`UInt64`, `String`, …).
    pub value_type: &'static str,
    pub default: SettingDefault,
    pub description: &'static str,
    pub min: &'static str,
    pub max: &'static str,
    pub readonly: bool,
}

impl SettingSpec {
    /// The default as a `LiteralValue` for the settings row set.
    pub fn row(&self) -> Vec<LiteralValue> {
        let default = self.default.text();
        vec![
            LiteralValue::String(self.name.into()),
            LiteralValue::String(default.clone()),
            LiteralValue::UInt(0),
            LiteralValue::String(self.description.into()),
            LiteralValue::String(self.min.into()),
            LiteralValue::String(self.max.into()),
            LiteralValue::UInt(u64::from(self.readonly)),
            LiteralValue::String(self.value_type.into()),
            LiteralValue::String(default),
        ]
    }
}

/// Every setting this build accepts, in `system.settings` order.
pub const DOCUMENTED: &[SettingSpec] = &[
    SettingSpec {
        name: MAX_RESULT_ROWS,
        value_type: "UInt64",
        default: SettingDefault::UInt(DEFAULT_MAX_RESULT_ROWS),
        description: "Maximum rows a single result may return before a 241 refusal (0 = unbounded)",
        min: "0",
        max: "18446744073709551615",
        readonly: false,
    },
    SettingSpec {
        name: READ_CONSISTENCY,
        value_type: "String",
        default: SettingDefault::Text("local"),
        description: "Read consistency: local, quorum or current_replica",
        min: "",
        max: "",
        readonly: false,
    },
    SettingSpec {
        name: READ_CONSISTENCY_TIMEOUT_MS,
        value_type: "UInt64",
        default: SettingDefault::UInt(DEFAULT_READ_CONSISTENCY_TIMEOUT_MS),
        description: "How long a quorum read waits for this replica to reach the group position before a named 159 (never a downgrade)",
        min: "1",
        max: "86400000",
        readonly: false,
    },
    SettingSpec {
        name: OPTIMIZE_JOIN_ORDER,
        value_type: "UInt8",
        default: SettingDefault::Text("1"),
        description: "Cost-based join reorder: 1 enabled, 0 keeps the written order",
        min: "0",
        max: "1",
        readonly: false,
    },
    SettingSpec {
        name: INDEX_GRANULARITY,
        value_type: "UInt64",
        default: SettingDefault::UInt(DEFAULT_INDEX_GRANULARITY as u64),
        description: "Rows per granule; the part writer and prune use this value",
        min: "1",
        max: "1048576",
        readonly: false,
    },
    SettingSpec {
        name: MAX_CONCURRENT_QUERIES,
        value_type: "UInt64",
        default: SettingDefault::UInt(DEFAULT_MAX_CONCURRENT_PER_NODE as u64),
        description: "Maximum concurrent queries admitted per node before a 202 refusal",
        min: "0",
        max: "4294967295",
        readonly: false,
    },
    SettingSpec {
        name: MAX_CONCURRENT_QUERIES_PER_NAMESPACE,
        value_type: "UInt64",
        default: SettingDefault::UInt(DEFAULT_MAX_CONCURRENT_PER_NAMESPACE as u64),
        description: "Maximum concurrent queries admitted per namespace before a 202 refusal",
        min: "0",
        max: "4294967295",
        readonly: false,
    },
    SettingSpec {
        name: MAX_MEMORY_BYTES,
        value_type: "UInt64",
        default: SettingDefault::UInt(DEFAULT_MAX_MEMORY),
        description: "Admitted query memory ceiling in bytes before a 241 refusal",
        min: "0",
        max: "18446744073709551615",
        readonly: false,
    },
    SettingSpec {
        name: MAX_TABLE_FUNCTION_ROWS,
        value_type: "UInt64",
        default: SettingDefault::UInt(DEFAULT_MAX_TABLE_FUNCTION_ROWS),
        description: "Maximum rows a safe table function (numbers, values, generateRandom) may produce before a 241 refusal (0 = unbounded)",
        min: "0",
        max: "18446744073709551615",
        readonly: false,
    },
    SettingSpec {
        name: INSERT_QUORUM,
        value_type: "UInt64",
        default: SettingDefault::UInt(DEFAULT_INSERT_QUORUM),
        description: "Durable replica acks per shard required before a Distributed INSERT acks; above the ready replica count is a named 159",
        min: "1",
        max: "65535",
        readonly: false,
    },
    SettingSpec {
        name: SKIP_UNAVAILABLE_SHARDS,
        value_type: "UInt8",
        default: SettingDefault::Text("0"),
        description: "Return an explicitly marked partial result when a shard is unavailable: 1 on, 0 fails the statement",
        min: "0",
        max: "1",
        readonly: false,
    },
    SettingSpec {
        name: MAX_UNAVAILABLE_SHARDS,
        value_type: "UInt64",
        default: SettingDefault::UInt(DEFAULT_MAX_UNAVAILABLE_SHARDS),
        description: "Failed-shard budget for an opt-in partial result; exceeding it is a named 159",
        min: "0",
        max: "65535",
        readonly: false,
    },
    SettingSpec {
        name: DISTRIBUTED_SHARD_TIMEOUT_MS,
        value_type: "UInt64",
        default: SettingDefault::UInt(DEFAULT_DISTRIBUTED_SHARD_TIMEOUT_MS),
        description: "Coordinator wait per shard before cancelling it (and retrying another replica for a read)",
        min: "1",
        max: "86400000",
        readonly: false,
    },
    SettingSpec {
        name: DISTRIBUTED_READ_RETRIES,
        value_type: "UInt64",
        default: SettingDefault::UInt(DEFAULT_DISTRIBUTED_READ_RETRIES),
        description: "Additional ready replicas a distributed read may try before failing the statement",
        min: "0",
        max: "16",
        readonly: false,
    },
    SettingSpec {
        name: DISTRIBUTED_MAX_IN_FLIGHT_SHARDS,
        value_type: "UInt64",
        default: SettingDefault::UInt(DEFAULT_DISTRIBUTED_MAX_IN_FLIGHT_SHARDS),
        description: "Most shard fragments one coordinator keeps in flight at once; a slow shard never exhausts coordinator memory",
        min: "1",
        max: "1024",
        readonly: false,
    },
    SettingSpec {
        name: MAX_COMPOSITE_TYPE_DEPTH,
        value_type: "UInt16",
        default: SettingDefault::UInt(spacestorage_types::MAX_COMPOSITE_TYPE_DEPTH as u64),
        description: "Declared Array/Tuple/Map/Nested nesting bound; a deeper DDL type is refused 36",
        min: "0",
        max: "65535",
        readonly: true,
    },
    SettingSpec {
        name: JSON_MAX_DYNAMIC_PATHS,
        value_type: "UInt32",
        default: SettingDefault::UInt(spacestorage_types::DEFAULT_JSON_MAX_DYNAMIC_PATHS as u64),
        description: "Default JSON dynamic-path budget; exceeding the declared budget is refused 36",
        min: "0",
        max: "4294967295",
        readonly: true,
    },
    SettingSpec {
        name: JSON_MAX_DYNAMIC_TYPES,
        value_type: "UInt32",
        default: SettingDefault::UInt(spacestorage_types::DEFAULT_JSON_MAX_DYNAMIC_TYPES as u64),
        description: "Default JSON dynamic-type budget; exceeding the declared budget is refused 36",
        min: "0",
        max: "4294967295",
        readonly: true,
    },
    SettingSpec {
        name: JSON_MAX_DYNAMIC_DEPTH,
        value_type: "UInt16",
        default: SettingDefault::UInt(spacestorage_types::DEFAULT_JSON_MAX_DYNAMIC_DEPTH as u64),
        description: "Default JSON dynamic-depth budget; exceeding the declared budget is refused 36",
        min: "0",
        max: "65535",
        readonly: true,
    },
    SettingSpec {
        name: VARIANT_MAX_TYPES,
        value_type: "UInt32",
        default: SettingDefault::UInt(spacestorage_types::MAX_VARIANT_TYPES as u64),
        description: "Variant alternative cap; a longer declared list is refused 36",
        min: "0",
        max: "4294967295",
        readonly: true,
    },
    SettingSpec {
        name: DYNAMIC_MAX_TYPES,
        value_type: "UInt32",
        default: SettingDefault::UInt(spacestorage_types::DEFAULT_DYNAMIC_MAX_TYPES as u64),
        description: "Default Dynamic type-count bound; exceeding the declared bound is refused 36",
        min: "0",
        max: "4294967295",
        readonly: true,
    },
];

/// The `system.settings` / `SHOW SETTINGS` schema, in ClickHouse column order.
pub fn settings_columns() -> Vec<(String, ValueDomain)> {
    vec![
        ("name".into(), ValueDomain::Utf8),
        ("value".into(), ValueDomain::Utf8),
        ("changed".into(), ValueDomain::Uint8),
        ("description".into(), ValueDomain::Utf8),
        ("min".into(), ValueDomain::Utf8),
        ("max".into(), ValueDomain::Utf8),
        ("readonly".into(), ValueDomain::Uint8),
        ("type".into(), ValueDomain::Utf8),
        ("default".into(), ValueDomain::Utf8),
    ]
}

/// The documented defaults a fresh session starts with.
pub fn default_settings() -> BTreeMap<String, String> {
    DOCUMENTED
        .iter()
        .map(|spec| (spec.name.to_string(), spec.default.text()))
        .collect()
}

/// The spec for a setting name (case-insensitive), or `None` for an unknown key.
pub fn spec(name: &str) -> Option<&'static SettingSpec> {
    DOCUMENTED
        .iter()
        .find(|spec| spec.name.eq_ignore_ascii_case(name))
}

/// Canonicalise a setting name to its documented spelling.
pub fn canonical_name(name: &str) -> Option<&'static str> {
    spec(name).map(|spec| spec.name)
}

/// Validate a value for `name`, returning the canonical text. An unknown name or
/// an out-of-range/invalid value is `None`; the caller turns that into `36`
/// naming the key and value. A value is refused, never silently clamped.
pub fn validate(name: &str, value: &str) -> Option<String> {
    let spec = spec(name)?;
    match spec.name {
        MAX_RESULT_ROWS => value.trim().parse::<u64>().ok().map(|value| value.to_string()),
        MAX_CONCURRENT_QUERIES | MAX_CONCURRENT_QUERIES_PER_NAMESPACE => value
            .trim()
            .parse::<u32>()
            .ok()
            .map(|value| value.to_string()),
        MAX_MEMORY_BYTES => value.trim().parse::<u64>().ok().map(|value| value.to_string()),
        MAX_TABLE_FUNCTION_ROWS => {
            value.trim().parse::<u64>().ok().map(|value| value.to_string())
        }
        INDEX_GRANULARITY => value
            .trim()
            .parse::<u32>()
            .ok()
            .filter(|value| (1..=1_048_576).contains(value))
            .map(|value| value.to_string()),
        OPTIMIZE_JOIN_ORDER | SKIP_UNAVAILABLE_SHARDS => match value.trim() {
            "0" | "1" => Some(value.trim().to_string()),
            _ => None,
        },
        INSERT_QUORUM => value
            .trim()
            .parse::<u64>()
            .ok()
            .filter(|value| (1..=65_535).contains(value))
            .map(|value| value.to_string()),
        MAX_UNAVAILABLE_SHARDS => value
            .trim()
            .parse::<u64>()
            .ok()
            .filter(|value| *value <= 65_535)
            .map(|value| value.to_string()),
        DISTRIBUTED_SHARD_TIMEOUT_MS => value
            .trim()
            .parse::<u64>()
            .ok()
            .filter(|value| (1..=86_400_000).contains(value))
            .map(|value| value.to_string()),
        DISTRIBUTED_READ_RETRIES => value
            .trim()
            .parse::<u64>()
            .ok()
            .filter(|value| *value <= 16)
            .map(|value| value.to_string()),
        DISTRIBUTED_MAX_IN_FLIGHT_SHARDS => value
            .trim()
            .parse::<u64>()
            .ok()
            .filter(|value| (1..=1024).contains(value))
            .map(|value| value.to_string()),
        READ_CONSISTENCY => match value {
            "local" | "quorum" | "current_replica" => Some(value.to_string()),
            _ => None,
        },
        READ_CONSISTENCY_TIMEOUT_MS => value
            .trim()
            .parse::<u64>()
            .ok()
            .filter(|value| (1..=86_400_000).contains(value))
            .map(|value| value.to_string()),
        MAX_COMPOSITE_TYPE_DEPTH => {
            let depth = value.trim().parse::<u16>().ok()?;
            (depth == spacestorage_types::MAX_COMPOSITE_TYPE_DEPTH).then(|| depth.to_string())
        }
        JSON_MAX_DYNAMIC_PATHS => {
            let paths = value.trim().parse::<u32>().ok()?;
            (paths == spacestorage_types::DEFAULT_JSON_MAX_DYNAMIC_PATHS).then(|| paths.to_string())
        }
        JSON_MAX_DYNAMIC_TYPES => {
            let types = value.trim().parse::<u32>().ok()?;
            (types == spacestorage_types::DEFAULT_JSON_MAX_DYNAMIC_TYPES).then(|| types.to_string())
        }
        JSON_MAX_DYNAMIC_DEPTH => {
            let depth = value.trim().parse::<u16>().ok()?;
            (depth == spacestorage_types::DEFAULT_JSON_MAX_DYNAMIC_DEPTH).then(|| depth.to_string())
        }
        VARIANT_MAX_TYPES => {
            let types = value.trim().parse::<u32>().ok()?;
            (types == spacestorage_types::MAX_VARIANT_TYPES).then(|| types.to_string())
        }
        DYNAMIC_MAX_TYPES => {
            let types = value.trim().parse::<u32>().ok()?;
            (types == spacestorage_types::DEFAULT_DYNAMIC_MAX_TYPES).then(|| types.to_string())
        }
        _ => None,
    }
}

/// The effective result-row cap for a plan, or `None` when unbounded.
pub fn max_result_rows(settings: &BTreeMap<String, String>) -> Option<u64> {
    let value = settings
        .get(MAX_RESULT_ROWS)
        .cloned()
        .unwrap_or_else(|| DEFAULT_MAX_RESULT_ROWS.to_string());
    match value.trim().parse::<u64>() {
        Ok(0) => None,
        Ok(limit) => Some(limit),
        // An unparseable value can only come from a hand-built plan; the
        // documented default bounds it rather than silently meaning "unbounded".
        Err(_) => Some(DEFAULT_MAX_RESULT_ROWS),
    }
}

/// `FR-CH-127`: the durable replica acks one shard insert needs.
pub fn insert_quorum(settings: &BTreeMap<String, String>) -> u64 {
    setting_uint(settings, INSERT_QUORUM, DEFAULT_INSERT_QUORUM)
}

/// `FR-CH-148`: the quorum-read wait before a named `159`.
pub fn read_consistency_timeout_ms(settings: &BTreeMap<String, String>) -> u64 {
    setting_uint(
        settings,
        READ_CONSISTENCY_TIMEOUT_MS,
        DEFAULT_READ_CONSISTENCY_TIMEOUT_MS,
    )
}

/// `FR-CH-131`: whether a read may return an explicitly marked partial result.
pub fn skip_unavailable_shards(settings: &BTreeMap<String, String>) -> bool {
    setting_uint(settings, SKIP_UNAVAILABLE_SHARDS, 0) != 0
}

/// `FR-CH-131`: the failed-shard budget an opt-in partial result may spend.
pub fn max_unavailable_shards(settings: &BTreeMap<String, String>) -> u64 {
    setting_uint(settings, MAX_UNAVAILABLE_SHARDS, DEFAULT_MAX_UNAVAILABLE_SHARDS)
}

/// `FR-CH-129`: the coordinator's wait for one shard before cancelling it.
pub fn distributed_shard_timeout_ms(settings: &BTreeMap<String, String>) -> u64 {
    setting_uint(
        settings,
        DISTRIBUTED_SHARD_TIMEOUT_MS,
        DEFAULT_DISTRIBUTED_SHARD_TIMEOUT_MS,
    )
}

/// `FR-CH-130`: how many additional ready replicas a read may try.
pub fn distributed_read_retries(settings: &BTreeMap<String, String>) -> u64 {
    setting_uint(
        settings,
        DISTRIBUTED_READ_RETRIES,
        DEFAULT_DISTRIBUTED_READ_RETRIES,
    )
}

/// `FR-CH-137`: the coordinator's in-flight shard bound. A value below one is
/// clamped to one so a hand-built plan cannot deadlock the coordinator.
pub fn distributed_max_in_flight_shards(settings: &BTreeMap<String, String>) -> usize {
    setting_uint(
        settings,
        DISTRIBUTED_MAX_IN_FLIGHT_SHARDS,
        DEFAULT_DISTRIBUTED_MAX_IN_FLIGHT_SHARDS,
    )
    .max(1) as usize
}

/// Read one documented unsigned setting, falling back to its documented default
/// for a hand-built/unparseable value instead of meaning "zero" by accident.
fn setting_uint(settings: &BTreeMap<String, String>, name: &str, default: u64) -> u64 {
    settings
        .get(name)
        .and_then(|value| value.trim().parse::<u64>().ok())
        .unwrap_or(default)
}

/// The effective safe-table-function row cap, or `None` when unbounded.
pub fn max_table_function_rows(settings: &BTreeMap<String, String>) -> Option<u64> {
    let value = settings
        .get(MAX_TABLE_FUNCTION_ROWS)
        .cloned()
        .unwrap_or_else(|| DEFAULT_MAX_TABLE_FUNCTION_ROWS.to_string());
    match value.trim().parse::<u64>() {
        Ok(0) => None,
        Ok(limit) => Some(limit),
        Err(_) => Some(DEFAULT_MAX_TABLE_FUNCTION_ROWS),
    }
}

/// One `system.settings` row per documented setting: the spec row with the
/// effective `value` and a `changed` flag that is `1` only when the effective
/// value differs from the documented default (`FR-CH-019`). A setting the
/// connection always carries (e.g. the effective read consistency) is therefore
/// not reported as changed while it keeps its default value.
pub fn settings_rows(settings: &BTreeMap<String, String>) -> Vec<Vec<LiteralValue>> {
    DOCUMENTED
        .iter()
        .map(|spec| {
            let default = spec.default.text();
            let mut row = spec.row();
            let value = settings.get(spec.name).map(String::as_str).unwrap_or(&default);
            row[1] = LiteralValue::String(value.to_string());
            row[2] = LiteralValue::UInt(u64::from(value != default));
            row
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn documented_defaults_round_trip_and_validate() {
        let defaults = default_settings();
        assert_eq!(defaults.len(), DOCUMENTED.len());
        for spec in DOCUMENTED {
            let default = spec.default.text();
            assert_eq!(defaults.get(spec.name).map(String::as_str), Some(default.as_str()));
            assert!(validate(spec.name, &default).is_some(), "{}", spec.name);
        }
        assert_eq!(validate(MAX_RESULT_ROWS, "10"), Some("10".into()));
        assert_eq!(validate(MAX_RESULT_ROWS, "-1"), None);
        assert_eq!(validate(MAX_RESULT_ROWS, "18446744073709551616"), None);
        assert_eq!(validate(READ_CONSISTENCY, "eventual"), None);
        assert_eq!(validate("not_a_setting", "1"), None);
    }

    #[test]
    fn documented_limits_use_the_enforced_constants() {
        assert_eq!(
            spec(MAX_CONCURRENT_QUERIES).unwrap().default,
            SettingDefault::UInt(u64::from(DEFAULT_MAX_CONCURRENT_PER_NODE))
        );
        assert_eq!(
            spec(MAX_CONCURRENT_QUERIES_PER_NAMESPACE).unwrap().default,
            SettingDefault::UInt(u64::from(DEFAULT_MAX_CONCURRENT_PER_NAMESPACE))
        );
        assert_eq!(
            spec(MAX_MEMORY_BYTES).unwrap().default,
            SettingDefault::UInt(DEFAULT_MAX_MEMORY)
        );
        assert_eq!(
            spec(MAX_RESULT_ROWS).unwrap().default,
            SettingDefault::UInt(DEFAULT_MAX_RESULT_ROWS)
        );
        assert_eq!(validate(MAX_CONCURRENT_QUERIES, "4294967296"), None);
        assert_eq!(validate(MAX_CONCURRENT_QUERIES, "0"), Some("0".into()));
    }

    #[test]
    fn max_result_rows_zero_is_unbounded_and_bad_values_default() {
        let mut settings = BTreeMap::new();
        assert_eq!(max_result_rows(&settings), Some(DEFAULT_MAX_RESULT_ROWS));
        settings.insert(MAX_RESULT_ROWS.into(), "0".into());
        assert_eq!(max_result_rows(&settings), None);
        settings.insert(MAX_RESULT_ROWS.into(), "5".into());
        assert_eq!(max_result_rows(&settings), Some(5));
        settings.insert(MAX_RESULT_ROWS.into(), "garbage".into());
        assert_eq!(max_result_rows(&settings), Some(DEFAULT_MAX_RESULT_ROWS));
    }

    #[test]
    fn settings_rows_mark_changed_values() {
        let mut settings = BTreeMap::new();
        settings.insert(MAX_RESULT_ROWS.into(), "3".into());
        let rows = settings_rows(&settings);
        let row = rows
            .iter()
            .find(|row| matches!(&row[0], LiteralValue::String(name) if name == MAX_RESULT_ROWS))
            .unwrap();
        assert_eq!(row[1], LiteralValue::String("3".into()));
        assert_eq!(row[2], LiteralValue::UInt(1));
        let consistency = rows
            .iter()
            .find(|row| matches!(&row[0], LiteralValue::String(name) if name == READ_CONSISTENCY))
            .unwrap();
        assert_eq!(consistency[1], LiteralValue::String("local".into()));
        assert_eq!(consistency[2], LiteralValue::UInt(0));

        // Carrying the documented default explicitly is not "changed".
        let mut explicit_default = BTreeMap::new();
        explicit_default.insert(READ_CONSISTENCY.into(), "local".into());
        let rows = settings_rows(&explicit_default);
        let consistency = rows
            .iter()
            .find(|row| matches!(&row[0], LiteralValue::String(name) if name == READ_CONSISTENCY))
            .unwrap();
        assert_eq!(consistency[2], LiteralValue::UInt(0));
    }
}
