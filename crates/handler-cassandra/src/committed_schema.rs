//! Merge committed `ContainerDefinitionRecord` rows into the CQL schema registry.

use std::collections::{BTreeMap, BTreeSet};

use spacestorage_types::{
    ContainerDefinition, ContainerDefinitionRecord, ContainerSchema, Field, L3Model,
    StorageModeChoice, ValueDomain,
};
use uuid::Uuid;

use crate::error::{CassandraError, Result};
use crate::schema::{
    Column, ColumnKind, Keyspace, ReplicationStrategy, Schema, SchemaError, Table,
    TableDefinition, TableOptions,
};
use spacestorage_types::CqlType;

fn is_committed_table(record: &ContainerDefinitionRecord) -> bool {
    matches!(
        record.type_name.as_str(),
        "table" | "cassandra_table" | "relational_table"
    )
}

fn committed_table_names(
    records: &[ContainerDefinitionRecord],
) -> BTreeSet<(String, String)> {
    let mut names = BTreeSet::new();
    for record in records {
        if !is_committed_table(record) {
            continue;
        }
        let keyspace = record.namespace.clone();
        let table_name = record
            .name
            .rsplit('.')
            .next()
            .unwrap_or(record.name.as_str())
            .to_ascii_lowercase();
        names.insert((keyspace.to_ascii_lowercase(), table_name));
    }
    names
}

fn is_user_keyspace(name: &str) -> bool {
    !matches!(
        name.to_ascii_lowercase().as_str(),
        "system"
            | "system_schema"
            | "system_auth"
            | "system_distributed"
            | "system_traces"
            | "system_views"
    )
}

/// Install committed tables and drop local CQL tables whose committed definition
/// was removed (`030` T133).
pub(crate) fn reconcile_committed_containers(
    schema: &mut Schema,
    product_namespace: &str,
    records: &[ContainerDefinitionRecord],
) -> Result<(Vec<(String, String, Uuid)>, Vec<(String, String)>)> {
    let added = merge_committed_containers(schema, product_namespace, records)?;
    let committed = committed_table_names(records);
    let mut dropped = Vec::new();
    let keyspaces: Vec<String> = schema
        .keyspaces
        .keys()
        .filter(|name| is_user_keyspace(name))
        .cloned()
        .collect();
    for keyspace in keyspaces {
        let tables: Vec<String> = schema
            .keyspace(&keyspace)
            .map(|ks| ks.tables.keys().cloned().collect())
            .unwrap_or_default();
        for table in tables {
            let key = (keyspace.clone(), table.to_ascii_lowercase());
            if committed.contains(&key) {
                continue;
            }
            if let Some(ks) = schema.keyspace_mut(&keyspace) {
                ks.tables.remove(&table);
                dropped.push((keyspace.clone(), table));
            }
        }
    }
    if !dropped.is_empty() {
        schema.bump();
    }
    Ok((added, dropped))
}

/// Tables added to the in-memory schema (for opening stores).
pub(crate) fn merge_committed_containers(
    schema: &mut Schema,
    _product_namespace: &str,
    records: &[ContainerDefinitionRecord],
) -> Result<Vec<(String, String, Uuid)>> {
    let mut added = Vec::new();
    for record in records {
        if !is_committed_table(record) {
            continue;
        }
        let keyspace = record.namespace.clone();
        let table_name = record
            .name
            .rsplit('.')
            .next()
            .unwrap_or(record.name.as_str())
            .to_string();
        if schema.table(&keyspace, &table_name).is_some() {
            continue;
        }
        let container_schema = record
            .schema()
            .cloned()
            .or_else(default_committed_table_schema);
        let Some(container_schema) = container_schema else {
            continue;
        };
        let table =
            table_from_container_schema(&keyspace, &table_name, &container_schema, schema.schema_version)?;
        ensure_user_keyspace(schema, &keyspace);
        let ks = schema
            .keyspace_mut(&keyspace)
            .expect("keyspace inserted above");
        let id = table.id;
        ks.tables.insert(table.name.to_ascii_lowercase(), table);
        added.push((keyspace, table_name, id));
    }
    if !added.is_empty() {
        schema.bump();
    }
    Ok(added)
}

fn default_committed_table_schema() -> Option<ContainerSchema> {
    Some(ContainerSchema {
        fields: vec![
            Field {
                name: "id".into(),
                domain: ValueDomain::Utf8,
                nullable: false,
            },
            Field {
                name: "v".into(),
                domain: ValueDomain::Utf8,
                nullable: true,
            },
        ],
    })
}

fn ensure_user_keyspace(schema: &mut Schema, name: &str) {
    let key = name.to_ascii_lowercase();
    if schema.keyspaces.contains_key(&key) {
        return;
    }
    schema.keyspaces.insert(
        key.clone(),
        Keyspace {
            name: key,
            replication: ReplicationStrategy::Simple {
                replication_factor: 3,
            },
            durable_writes: true,
            tables: BTreeMap::new(),
            types: BTreeMap::new(),
            schema_version: schema.schema_version,
        },
    );
}

fn table_from_container_schema(
    keyspace: &str,
    name: &str,
    container_schema: &ContainerSchema,
    schema_version: Uuid,
) -> Result<Table> {
    if container_schema.fields.is_empty() {
        return Err(CassandraError::Schema(SchemaError::Invalid(
            "committed container schema has no fields".into(),
        )));
    }
    let pk_name = container_schema.fields[0].name.clone();
    let mut columns = Vec::new();
    for field in &container_schema.fields {
        columns.push(Column {
            name: field.name.clone(),
            ty: cql_type_for_domain(&field.domain),
            kind: ColumnKind::Regular,
            position: -1,
        });
    }
    let definition = TableDefinition {
        keyspace: keyspace.into(),
        name: name.into(),
        columns,
        partition_key: vec![pk_name],
        clustering_key: vec![],
        clustering_order: BTreeMap::new(),
        options: TableOptions::default(),
        compact_storage: false,
    };
    definition
        .validate(schema_version)
        .map_err(CassandraError::Schema)
}

fn domain_for_cql_type(ty: &CqlType) -> ValueDomain {
    match ty {
        CqlType::Boolean => ValueDomain::Bool,
        CqlType::Int => ValueDomain::Int32,
        CqlType::Bigint => ValueDomain::Int64,
        CqlType::Float => ValueDomain::Float32,
        CqlType::Double => ValueDomain::Float64,
        CqlType::Blob => ValueDomain::Bytes,
        CqlType::Uuid | CqlType::Timeuuid => ValueDomain::Uuid,
        CqlType::Timestamp => ValueDomain::Timestamp,
        _ => ValueDomain::Utf8,
    }
}

fn committed_container_name(product_namespace: &str, keyspace: &str, table_name: &str) -> String {
    if keyspace.eq_ignore_ascii_case(product_namespace) {
        table_name.to_string()
    } else {
        format!("{keyspace}.{table_name}")
    }
}

/// Build a cluster-metadata record for a user CQL table (`030` T126).
pub(crate) fn container_record_for_table(
    product_namespace: &str,
    keyspace: &str,
    table_name: &str,
    table: &Table,
) -> ContainerDefinitionRecord {
    let committed_name = committed_container_name(product_namespace, keyspace, table_name);
    let mut fields = Vec::new();
    let pk_set: std::collections::BTreeSet<_> = table
        .partition_key
        .iter()
        .chain(table.clustering_key.iter())
        .map(|name| name.as_str())
        .collect();
    for column in &table.columns {
        fields.push(Field {
            name: column.name.clone(),
            domain: domain_for_cql_type(&column.ty),
            nullable: !pk_set.contains(column.name.as_str()),
        });
    }
    let container_schema = ContainerSchema { fields };
    ContainerDefinitionRecord::new(
        keyspace,
        &committed_name,
        spacestorage_types::container_id_for(keyspace, &committed_name),
        ContainerDefinition {
            type_name: L3Model::CassandraTable.machine_name().into(),
            mode: StorageModeChoice::Persistent,
            multi_active: false,
            schema: Some(container_schema),
            encryption: None,
        },
        "default",
    )
}

fn cql_type_for_domain(domain: &ValueDomain) -> CqlType {
    match domain {
        ValueDomain::Bool => CqlType::parse("boolean").unwrap(),
        ValueDomain::Int32 => CqlType::parse("int").unwrap(),
        ValueDomain::Int64 | ValueDomain::Uint64 => CqlType::parse("bigint").unwrap(),
        ValueDomain::Float32 => CqlType::parse("float").unwrap(),
        ValueDomain::Float64 => CqlType::parse("double").unwrap(),
        ValueDomain::Bytes => CqlType::parse("blob").unwrap(),
        ValueDomain::Uuid => CqlType::parse("uuid").unwrap(),
        ValueDomain::Timestamp => CqlType::parse("timestamp").unwrap(),
        _ => CqlType::parse("text").unwrap(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use spacestorage_types::{
        ContainerDefinition, StorageModeChoice, container_id_for,
    };

    #[test]
    fn reconcile_removes_table_when_committed_metadata_is_gone() {
        let mut schema = Schema::new("lab").with_system_keyspaces();
        let record = ContainerDefinitionRecord::new(
            "analytics",
            "analytics.events",
            container_id_for("analytics", "analytics.events"),
            ContainerDefinition {
                type_name: "table".into(),
                mode: StorageModeChoice::Persistent,
                multi_active: false,
                schema: None,
                encryption: None,
            },
            "default",
        );
        reconcile_committed_containers(&mut schema, "demo", std::slice::from_ref(&record))
            .unwrap();
        assert!(schema.table("analytics", "events").is_some());
        reconcile_committed_containers(&mut schema, "demo", &[]).unwrap();
        assert!(schema.table("analytics", "events").is_none());
    }

    #[test]
    fn merge_installs_harness_table_from_committed_metadata() {
        let mut schema = Schema::new("lab").with_system_keyspaces();
        let record = ContainerDefinitionRecord::new(
            "demo",
            "t",
            container_id_for("demo", "t"),
            ContainerDefinition {
                type_name: "table".into(),
                mode: StorageModeChoice::Persistent,
                multi_active: false,
                schema: None,
                encryption: None,
            },
            "default",
        );
        let added = merge_committed_containers(&mut schema, "demo", &[record]).unwrap();
        assert_eq!(added.len(), 1);
        let table = schema.table("demo", "t").unwrap();
        assert_eq!(table.partition_key, vec!["id"]);
        assert!(table.column("v").is_some());
    }
}