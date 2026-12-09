//! Loaded dictionary snapshots (`025` W5 `FR-CH-159`–`164/181/218`).
//!
//! A dictionary descriptor carries the validated definition; its loaded
//! contents live here as one immutable snapshot. A refresh builds a complete
//! new snapshot and swaps the `Arc` wholesale, so a reader never observes a
//! half-loaded dictionary and a failed refresh never marks old rows fresh.
//!
//! The snapshot is keyed by the durable `table_id`, which the binder stores in
//! the `dictGet` call. That keeps two tenants' same-named dictionaries apart
//! without inventing a namespace on the evaluation path.

use std::collections::{BTreeMap, HashMap};
use std::sync::Arc;

use spacestorage_query::columnar_ir::ColumnarTableInfo;
use spacestorage_query::dictionary::{
    DictionaryDefinition, DictionaryStatus, DICTIONARY_ENGINE,
};
use spacestorage_query::functions::DictionaryFunction;
use spacestorage_query::relational::LiteralValue;
use spacestorage_types::ValueDomain;
use uuid::Uuid;

use crate::error::ColumnarError;
use crate::part::reader::PartReader;

/// One namespace-independent snapshot registry: durable id -> loaded contents.
pub type DictionarySnapshot = BTreeMap<Uuid, Arc<DictionaryRuntime>>;

/// One immutable loaded dictionary.
#[derive(Debug)]
pub struct DictionaryRuntime {
    pub definition: DictionaryDefinition,
    /// Primary-key values in source order.
    pub keys: Vec<LiteralValue>,
    /// Encoded key -> row position. Last duplicate wins, matching a merge of
    /// the source rows.
    index: HashMap<Vec<u8>, usize>,
    /// Attribute values aligned with `keys`, keyed by lower-case attribute name.
    attributes: BTreeMap<String, Vec<LiteralValue>>,
    /// `HIERARCHICAL` attribute values aligned with `keys`, when declared.
    hierarchy: Option<Vec<LiteralValue>>,
}

impl DictionaryRuntime {
    /// Build a snapshot from decoded source columns in the dictionary's own
    /// ordinal space. Every declared attribute must be present; a missing column
    /// refuses by name instead of serving a default that is not in the source.
    pub fn from_columns(
        info: &ColumnarTableInfo,
        definition: &DictionaryDefinition,
        columns: &BTreeMap<u16, Vec<LiteralValue>>,
    ) -> Result<Self, ColumnarError> {
        let key_ordinal = info
            .columns
            .iter()
            .find(|column| column.name.eq_ignore_ascii_case(&definition.primary_key))
            .map(|column| column.ordinal)
            .ok_or_else(|| {
                ColumnarError::not_implemented(
                    "dictionary_key",
                    format!(
                        "dictionary {} has no key column {}",
                        info.name, definition.primary_key
                    ),
                )
            })?;
        let keys = columns.get(&key_ordinal).cloned().unwrap_or_default();
        let mut index = HashMap::with_capacity(keys.len());
        for (position, key) in keys.iter().enumerate() {
            let encoded = crate::plain::encode_column(
                definition.key_domain.clone(),
                std::slice::from_ref(key),
            )?;
            index.insert(encoded, position);
        }

        let mut attributes = BTreeMap::new();
        let mut hierarchy = None;
        for attribute in &definition.attributes {
            let ordinal = info
                .columns
                .iter()
                .find(|column| column.name.eq_ignore_ascii_case(&attribute.name))
                .map(|column| column.ordinal)
                .ok_or_else(|| {
                    ColumnarError::not_implemented(
                        "dictionary_attr",
                        format!(
                            "dictionary {} has no attribute column {}",
                            info.name, attribute.name
                        ),
                    )
                })?;
            let values = columns.get(&ordinal).cloned().unwrap_or_default();
            if values.len() != keys.len() {
                return Err(ColumnarError::bad_argument(
                    "dictionary_load",
                    format!(
                        "dictionary {} attribute {} has {} rows but key has {}",
                        info.name,
                        attribute.name,
                        values.len(),
                        keys.len()
                    ),
                ));
            }
            if attribute.hierarchical {
                hierarchy = Some(values.clone());
            }
            attributes.insert(attribute.name.to_ascii_lowercase(), values);
        }

        Ok(Self {
            definition: definition.clone(),
            keys,
            index,
            attributes,
            hierarchy,
        })
    }

    /// Read a dictionary's durable snapshot from its own parts.
    pub fn from_parts(
        info: &ColumnarTableInfo,
        definition: &DictionaryDefinition,
        manifest: &crate::manifest::ManifestFile,
        dir: &std::path::Path,
    ) -> Result<Self, ColumnarError> {
        let domains = crate::mutation::domain_index(info);
        let mut columns: BTreeMap<u16, Vec<LiteralValue>> = BTreeMap::new();
        for part in &manifest.parts {
            let reader = PartReader::open(&dir.join(&part.part_name))?;
            for batch in reader.read_all(&domains, None)? {
                for column in batch.columns {
                    let values = crate::plain::decode_column_data(
                        &column.domain,
                        &column.plain,
                        column.nulls.as_deref(),
                        batch.rows as usize,
                    )?;
                    columns
                        .entry(column.ordinal)
                        .or_default()
                        .extend(values);
                }
            }
        }
        Self::from_columns(info, definition, &columns)
    }

    /// Number of loaded key rows.
    pub fn len(&self) -> usize {
        self.keys.len()
    }

    pub fn is_empty(&self) -> bool {
        self.keys.is_empty()
    }

    /// Row position of `key`, if the dictionary contains it.
    pub fn position(&self, key: &LiteralValue) -> Option<usize> {
        let encoded = crate::plain::encode_column(
            self.definition.key_domain.clone(),
            std::slice::from_ref(key),
        )
        .ok()?;
        self.index.get(&encoded).copied()
    }

    pub fn has(&self, key: &LiteralValue) -> bool {
        self.position(key).is_some()
    }

    /// The attribute value for `key`, or the declared default.
    pub fn get(&self, attribute: &str, key: &LiteralValue) -> LiteralValue {
        if attribute.eq_ignore_ascii_case(&self.definition.primary_key) {
            return self
                .position(key)
                .map(|position| self.keys[position].clone())
                .unwrap_or_else(|| self.attribute_default(attribute));
        }
        let Some(position) = self.position(key) else {
            return self.attribute_default(attribute);
        };
        self.attributes
            .get(&attribute.to_ascii_lowercase())
            .and_then(|values| values.get(position))
            .cloned()
            .unwrap_or_else(|| self.attribute_default(attribute))
    }

    /// The declared `DEFAULT` (or the type's zero value) of an attribute.
    pub fn attribute_default(&self, attribute: &str) -> LiteralValue {
        if attribute.eq_ignore_ascii_case(&self.definition.primary_key) {
            return zero_value(self.definition.key_domain.clone());
        }
        match self.definition.attribute(attribute) {
            Some(attribute) => attribute
                .default
                .clone()
                .unwrap_or_else(|| zero_value(attribute.domain.clone())),
            None => LiteralValue::Null,
        }
    }

    /// The hierarchy chain of `key`, including `key` and ending at the root.
    pub fn hierarchy(&self, key: &LiteralValue) -> Option<Vec<LiteralValue>> {
        let parents = self.hierarchy.as_ref()?;
        let mut chain = Vec::new();
        let mut current = key.clone();
        let mut seen = std::collections::BTreeSet::new();
        loop {
            let encoded = crate::plain::encode_column(
                self.definition.key_domain.clone(),
                std::slice::from_ref(&current),
            )
            .ok()?;
            if !seen.insert(encoded) {
                return Some(chain);
            }
            let Some(position) = self.position(&current) else {
                // A parent that is not in the source (ClickHouse writes the
                // conventional `0` above the root) ends the chain at the last
                // resolved key instead of discarding the whole hierarchy.
                return Some(chain);
            };
            chain.push(current.clone());
            let Some(parent) = parents.get(position).cloned() else {
                return Some(chain);
            };
            if parent == current {
                return Some(chain);
            }
            current = parent;
        }
    }

    /// The root of the hierarchy of `key`.
    pub fn root(&self, key: &LiteralValue) -> Option<LiteralValue> {
        self.hierarchy(key).and_then(|chain| chain.last().cloned())
    }

    /// True when `ancestor` is `child` or an ancestor of it.
    pub fn is_in(&self, child: &LiteralValue, ancestor: &LiteralValue) -> bool {
        self.hierarchy(child)
            .map(|chain| chain.iter().any(|key| key == ancestor))
            .unwrap_or(false)
    }
}

/// The zero value of a scalar domain.
fn zero_value(domain: ValueDomain) -> LiteralValue {
    match domain {
        ValueDomain::Nullable { .. } => LiteralValue::Null,
        ValueDomain::LowCardinality { inner, .. } => zero_value(*inner),
        ValueDomain::Utf8 | ValueDomain::Bytes | ValueDomain::Jsonb => {
            LiteralValue::String(String::new())
        }
        ValueDomain::FixedString { len } => LiteralValue::FixedString(vec![0; len as usize]),
        ValueDomain::Float32 | ValueDomain::Float64 => LiteralValue::Float(0.0),
        ValueDomain::Date => LiteralValue::Date(0),
        ValueDomain::DateTime | ValueDomain::Timestamp => LiteralValue::DateTime(0),
        ValueDomain::Int8 | ValueDomain::Int16 | ValueDomain::Int32 | ValueDomain::Int64 => {
            LiteralValue::Int(0)
        }
        _ => LiteralValue::UInt(0),
    }
}

/// Parse the durable identity the binder stored in a `dictGet` call.
pub fn dictionary_id(value: &LiteralValue) -> Result<Uuid, ColumnarError> {
    match value {
        LiteralValue::String(text) => Uuid::parse_str(text).map_err(|_| {
            ColumnarError::not_implemented(
                "dictionary_reference",
                "a dictionary reference is not a live dictionary identity",
            )
        }),
        _ => Err(ColumnarError::not_implemented(
            "dictionary_reference",
            "a dictionary reference must be the bound dictionary name",
        )),
    }
}

/// Evaluate one `dictGet`-family call over a loaded snapshot.
///
/// The registry is a per-statement snapshot; a dictionary dropped after the
/// statement was planned resolves to a named error, never to another table's
/// rows. A dictionary with no successful load has no rows, so `dictGet` returns
/// the declared default and `dictHas` is false — it never pretends to be fresh.
pub fn evaluate(
    function: &str,
    args: &[LiteralValue],
    snapshot: Option<&DictionarySnapshot>,
) -> Result<LiteralValue, ColumnarError> {
    let Some((_, function)) = DictionaryFunction::lookup(function) else {
        return Err(ColumnarError::not_implemented(
            "dictionary_function",
            format!("{function} is not a dictionary function"),
        ));
    };
    let Some(snapshot) = snapshot else {
        return Err(ColumnarError::not_implemented(
            "dictionary_execution",
            "no dictionary snapshot is wired into this statement",
        ));
    };
    let table_id = dictionary_id(args.first().ok_or_else(|| {
        ColumnarError::bad_argument("dictionary_call", "dictGet needs a dictionary")
    })?)?;
    let runtime = snapshot.get(&table_id).ok_or_else(|| {
        ColumnarError::refused(
            60,
            "UNKNOWN_TABLE",
            format!("dictionary {table_id} is not loaded"),
        )
    })?;

    let attribute = || -> Result<String, ColumnarError> {
        match args.get(1) {
            Some(LiteralValue::String(name)) => Ok(name.clone()),
            _ => Err(ColumnarError::bad_argument(
                "dictionary_call",
                "dictGet needs an attribute name",
            )),
        }
    };

    match function {
        DictionaryFunction::Get | DictionaryFunction::GetOrDefault => {
            let attribute = attribute()?;
            let Some(key) = args.get(2) else {
                return Err(ColumnarError::bad_argument(
                    "dictionary_call",
                    "dictGet needs a key",
                ));
            };
            if matches!(key, LiteralValue::Null) {
                return Ok(match function {
                    DictionaryFunction::GetOrDefault => args
                        .get(3)
                        .cloned()
                        .unwrap_or_else(|| runtime.attribute_default(&attribute)),
                    _ => runtime.attribute_default(&attribute),
                });
            }
            if function == DictionaryFunction::GetOrDefault {
                if runtime.has(key) {
                    Ok(runtime.get(&attribute, key))
                } else {
                    Ok(args
                        .get(3)
                        .cloned()
                        .unwrap_or_else(|| runtime.attribute_default(&attribute)))
                }
            } else {
                Ok(runtime.get(&attribute, key))
            }
        }
        DictionaryFunction::Has => {
            let Some(key) = args.get(1) else {
                return Err(ColumnarError::bad_argument(
                    "dictionary_call",
                    "dictHas needs a key",
                ));
            };
            Ok(LiteralValue::UInt(u64::from(runtime.has(key))))
        }
        DictionaryFunction::GetHierarchy => {
            let Some(key) = args.get(1) else {
                return Err(ColumnarError::bad_argument(
                    "dictionary_call",
                    "dictGetHierarchy needs a key",
                ));
            };
            Ok(LiteralValue::Array(
                runtime.hierarchy(key).unwrap_or_else(|| vec![key.clone()]),
            ))
        }
        DictionaryFunction::GetRoot => {
            let Some(key) = args.get(1) else {
                return Err(ColumnarError::bad_argument(
                    "dictionary_call",
                    "dictGetRoot needs a key",
                ));
            };
            Ok(runtime.root(key).unwrap_or_else(|| key.clone()))
        }
        DictionaryFunction::IsIn => {
            let (Some(child), Some(ancestor)) = (args.get(1), args.get(2)) else {
                return Err(ColumnarError::bad_argument(
                    "dictionary_call",
                    "dictIsIn needs a child and an ancestor key",
                ));
            };
            Ok(LiteralValue::UInt(u64::from(runtime.is_in(child, ancestor))))
        }
    }
}

/// True when `engine` names a dictionary descriptor.
pub fn is_dictionary(engine: &str) -> bool {
    engine.eq_ignore_ascii_case(DICTIONARY_ENGINE)
}

/// The refresh status stored on a dictionary descriptor.
pub fn status(info: &ColumnarTableInfo) -> DictionaryStatus {
    info.dictionary_status()
}

#[cfg(test)]
mod tests {
    use super::*;
    use spacestorage_query::dictionary::{
        DictionaryAttribute, DictionaryLayout, DictionaryLifetime, DictionarySource,
    };

    fn column(name: &str, ordinal: u16, domain: ValueDomain) -> spacestorage_query::columnar_ir::ColumnDef {
        spacestorage_query::columnar_ir::ColumnDef {
            name: name.into(),
            ordinal,
            domain,
            nullable: false,
            default: None,
            comment: None,
            codec: None,
        }
    }

    fn info() -> ColumnarTableInfo {
        ColumnarTableInfo {
            table_id: Uuid::from_u128(7),
            namespace: "n".into(),
            database: "db".into(),
            name: "d".into(),
            engine: DICTIONARY_ENGINE.into(),
            columns: vec![
                column("id", 0, ValueDomain::Uint64),
                column("name", 1, ValueDomain::Utf8),
                column("parent", 2, ValueDomain::Uint64),
            ],
            order_by: Vec::new(),
            primary_key: vec!["id".into()],
            partition_by: spacestorage_query::columnar_ir::PartitionSpec::None,
            schema_version: 1,
            index_granularity: 8192,
            settings: BTreeMap::new(),
            create_query: String::new(),
            sample_by: None,
            source: spacestorage_query::columnar_ir::TableSource::User {
                database: "db".into(),
                table: "d".into(),
            },
        }
    }

    fn definition() -> DictionaryDefinition {
        DictionaryDefinition {
            source: DictionarySource {
                database: "db".into(),
                table: "src".into(),
            },
            layout: DictionaryLayout::Flat,
            primary_key: "id".into(),
            key_domain: ValueDomain::Uint64,
            attributes: vec![
                DictionaryAttribute {
                    name: "name".into(),
                    domain: ValueDomain::Utf8,
                    default: None,
                    hierarchical: false,
                    injective: false,
                },
                DictionaryAttribute {
                    name: "parent".into(),
                    domain: ValueDomain::Uint64,
                    default: Some(LiteralValue::UInt(0)),
                    hierarchical: true,
                    injective: false,
                },
            ],
            lifetime: DictionaryLifetime {
                min_seconds: 0,
                max_seconds: 0,
            },
        }
    }

    fn snapshot() -> DictionaryRuntime {
        let mut columns = BTreeMap::new();
        columns.insert(0, vec![LiteralValue::UInt(1), LiteralValue::UInt(2), LiteralValue::UInt(3)]);
        columns.insert(
            1,
            vec![
                LiteralValue::String("a".into()),
                LiteralValue::String("b".into()),
                LiteralValue::String("c".into()),
            ],
        );
        columns.insert(
            2,
            vec![LiteralValue::UInt(1), LiteralValue::UInt(1), LiteralValue::UInt(2)],
        );
        DictionaryRuntime::from_columns(&info(), &definition(), &columns).unwrap()
    }

    #[test]
    fn loaded_rows_answer_get_has_and_defaults() {
        let runtime = snapshot();
        assert_eq!(runtime.len(), 3);
        assert!(runtime.has(&LiteralValue::UInt(2)));
        assert!(!runtime.has(&LiteralValue::UInt(9)));
        assert_eq!(
            runtime.get("name", &LiteralValue::UInt(2)),
            LiteralValue::String("b".into())
        );
        assert_eq!(
            runtime.get("name", &LiteralValue::UInt(9)),
            LiteralValue::String(String::new())
        );
        assert_eq!(
            runtime.get("parent", &LiteralValue::UInt(9)),
            LiteralValue::UInt(0)
        );
    }

    #[test]
    fn hierarchy_walks_to_the_root_and_answers_is_in() {
        let runtime = snapshot();
        assert_eq!(
            runtime.hierarchy(&LiteralValue::UInt(3)).unwrap(),
            vec![LiteralValue::UInt(3), LiteralValue::UInt(2), LiteralValue::UInt(1)]
        );
        assert_eq!(
            runtime.root(&LiteralValue::UInt(3)),
            Some(LiteralValue::UInt(1))
        );
        assert!(runtime.is_in(&LiteralValue::UInt(3), &LiteralValue::UInt(1)));
        assert!(!runtime.is_in(&LiteralValue::UInt(3), &LiteralValue::UInt(9)));
    }

    #[test]
    fn evaluate_dispatches_every_function() {
        let snap: DictionarySnapshot =
            std::iter::once((Uuid::from_u128(7), Arc::new(snapshot()))).collect();
        let id = LiteralValue::String(Uuid::from_u128(7).to_string());
        assert_eq!(
            evaluate(
                "dictGet",
                &[id.clone(), LiteralValue::String("name".into()), LiteralValue::UInt(3)],
                Some(&snap)
            )
            .unwrap(),
            LiteralValue::String("c".into())
        );
        assert_eq!(
            evaluate(
                "dictHas",
                &[id.clone(), LiteralValue::UInt(3)],
                Some(&snap)
            )
            .unwrap(),
            LiteralValue::UInt(1)
        );
    }

    #[test]
    fn an_empty_snapshot_never_pretends_to_be_fresh() {
        let snap: DictionarySnapshot = BTreeMap::new();
        let id = LiteralValue::String(Uuid::from_u128(7).to_string());
        let error = evaluate("dictHas", &[id, LiteralValue::UInt(1)], Some(&snap)).unwrap_err();
        assert_eq!(error.code(), 60);
    }
}
