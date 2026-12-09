//! `025` W5 dictionaries (`FR-CH-159`–`164/181/218`).
//!
//! A `DICTIONARY` is an ordinary catalog object. Its declared source, layout,
//! key, attributes and lifetime are stored on the descriptor, so recovery and
//! `system.dictionaries` read the same definition the binder validated. The
//! dictionary's contents live in parts of its own table, written only by a
//! refresh; the definition here never carries data.
//!
//! Nothing is silently substituted: only the `FLAT` layout and the product
//! `CLICKHOUSE(TABLE …)` source are representable by this type. A layout or
//! source that is refused at bind never reaches the descriptor.

use serde::{Deserialize, Serialize};

use spacestorage_types::ValueDomain;

/// The engine name of a dictionary descriptor.
pub const DICTIONARY_ENGINE: &str = "Dictionary";

/// Reserved settings keys carrying the durable dictionary definition and its
/// refresh status. Like the view keys they are never ClickHouse settings.
pub const DICT_DEFINITION_KEY: &str = "spacestorage.dict_definition";
pub const DICT_STATUS_KEY: &str = "spacestorage.dict_status";

/// Reserved settings keys for a refreshable materialized view (`FR-CH-157`).
pub const MV_REFRESH_KEY: &str = "spacestorage.mv_refresh";
pub const MV_STATUS_KEY: &str = "spacestorage.mv_status";

/// True for the `Dictionary` engine.
pub fn is_dictionary_engine(engine: &str) -> bool {
    engine.eq_ignore_ascii_case(DICTIONARY_ENGINE)
}

/// The layouts this build implements. A layout that is not listed here is
/// refused by name at bind and can never be stored.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DictionaryLayout {
    /// `LAYOUT(FLAT())`: a single hash table over the key.
    Flat,
}

impl DictionaryLayout {
    /// Resolve a declared layout name. `None` means the build does not
    /// implement it; the caller refuses it by name rather than substituting.
    pub fn parse(name: &str) -> Option<Self> {
        match name.to_ascii_lowercase().as_str() {
            "flat" => Some(Self::Flat),
            _ => None,
        }
    }

    /// The exact spelling stored in the definition and shown by
    /// `system.dictionaries`.
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Flat => "Flat",
        }
    }
}

/// The dictionary's source. Only a product table is representable; external
/// readers are refused by name at bind (`FR-CH-160`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DictionarySource {
    pub database: String,
    pub table: String,
}

impl DictionarySource {
    /// Canonical `db.table` spelling.
    pub fn qualified(&self) -> String {
        format!("{}.{}", self.database, self.table)
    }
}

/// One non-key attribute of a dictionary.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct DictionaryAttribute {
    pub name: String,
    pub domain: ValueDomain,
    /// `DEFAULT <literal>` value, or `None` for the type's zero value.
    #[serde(default)]
    pub default: Option<crate::relational::LiteralValue>,
    /// `HIERARCHICAL` (`dictGetHierarchy`/`dictIsIn` follow this column).
    #[serde(default)]
    pub hierarchical: bool,
    /// `INJECTIVE`, recorded as declared.
    #[serde(default)]
    pub injective: bool,
}

/// `LIFETIME(MIN n MAX m)` in seconds.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct DictionaryLifetime {
    pub min_seconds: u64,
    pub max_seconds: u64,
}

impl DictionaryLifetime {
    /// The interval a refresh scheduler waits between attempts. `0` means the
    /// dictionary is only loaded by `CREATE`/`SYSTEM RELOAD DICTIONARY`.
    pub fn refresh_interval(self) -> Option<std::time::Duration> {
        if self.max_seconds == 0 {
            None
        } else {
            Some(std::time::Duration::from_secs(self.max_seconds))
        }
    }
}

/// The durable dictionary definition. Every field was validated by the binder;
/// the executor re-checks the source and layout before it reads anything.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct DictionaryDefinition {
    pub source: DictionarySource,
    pub layout: DictionaryLayout,
    /// The single `PRIMARY KEY` column.
    pub primary_key: String,
    pub key_domain: ValueDomain,
    pub attributes: Vec<DictionaryAttribute>,
    pub lifetime: DictionaryLifetime,
}

impl DictionaryDefinition {
    /// The attribute named `name`, if it is declared.
    pub fn attribute(&self, name: &str) -> Option<&DictionaryAttribute> {
        self.attributes
            .iter()
            .find(|attribute| attribute.name.eq_ignore_ascii_case(name))
    }

    /// The `HIERARCHICAL` attribute, when the dictionary declares one.
    pub fn hierarchy_attribute(&self) -> Option<&DictionaryAttribute> {
        self.attributes.iter().find(|attribute| attribute.hierarchical)
    }
}

/// The durable refresh status of a dictionary (`FR-CH-163/218`).
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct DictionaryStatus {
    /// Unix epoch milliseconds of the last successful refresh.
    #[serde(default)]
    pub last_success_ms: Option<i64>,
    /// Unix epoch milliseconds of the last attempt, success or failure.
    #[serde(default)]
    pub last_attempt_ms: Option<i64>,
    /// The last failure message. A successful refresh clears it; a failed one
    /// never clears the last success, and never marks the old data fresh.
    #[serde(default)]
    pub last_error: Option<String>,
    /// Rows currently served from the last successful load.
    #[serde(default)]
    pub elements: u64,
}

impl DictionaryStatus {
    /// `loaded`, `failed`, or `never` (nothing successful yet).
    pub fn status_name(&self) -> &'static str {
        match (&self.last_error, self.last_success_ms) {
            (Some(_), Some(_)) => "failed",
            (Some(_), None) => "never",
            (None, Some(_)) => "loaded",
            (None, None) => "never",
        }
    }
}

/// The durable refresh status of a refreshable materialized view (`FR-CH-157`).
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct MvRefreshStatus {
    #[serde(default)]
    pub last_success_ms: Option<i64>,
    #[serde(default)]
    pub last_attempt_ms: Option<i64>,
    #[serde(default)]
    pub last_error: Option<String>,
    #[serde(default)]
    pub rows_written: u64,
    #[serde(default)]
    pub elapsed_ms: u64,
}

impl MvRefreshStatus {
    /// `scheduled`, `running`, `finished`, `failed`.
    pub fn status_name(&self, running: bool) -> &'static str {
        if running {
            "running"
        } else if self.last_error.is_some() {
            "failed"
        } else if self.last_success_ms.is_some() {
            "finished"
        } else {
            "scheduled"
        }
    }
}
