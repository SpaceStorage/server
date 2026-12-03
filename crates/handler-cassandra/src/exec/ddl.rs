//! CQL data-definition language: keyspaces, tables, indexes, types and views.
//!
//! DDL mutates the [`Schema`] registry and returns the side effects the engine
//! must apply to table stores (open, drop, truncate). Nothing here touches disk:
//! the engine persists the schema and reconciles stores after a successful
//! change.

use super::*;

use crate::ast::{AlterTableOp, AlterType, BinOp};
use crate::schema::{CompactionStrategy, ReplicationStrategy, SchemaError};
use uuid::Uuid;

// ---------------------------------------------------------------------------
// Entry point
// ---------------------------------------------------------------------------

/// Apply one schema statement to the registry.
///
/// `default_keyspace` is the session keyspace, used to qualify unqualified
/// object names.
pub fn apply_ddl(
    schema: &mut Schema,
    statement: &Statement,
    default_keyspace: &str,
) -> Result<DdlOutcome> {
    match statement {
        Statement::CreateKeyspace(c) => create_keyspace(schema, c),
        Statement::AlterKeyspace(a) => alter_keyspace(schema, a),
        Statement::DropKeyspace { name, if_exists } => {
            drop_keyspace(schema, name, *if_exists)
        }
        Statement::CreateTable(c) => create_table(schema, default_keyspace, c),
        Statement::AlterTable(a) => alter_table(schema, default_keyspace, a),
        Statement::DropTable { table, if_exists } => {
            drop_table(schema, default_keyspace, table, *if_exists)
        }
        Statement::Truncate { table } => truncate_table(schema, default_keyspace, table),
        Statement::CreateIndex(c) => create_index(schema, default_keyspace, c),
        Statement::DropIndex {
            keyspace,
            name,
            if_exists,
        } => drop_index(
            schema,
            keyspace.as_deref().unwrap_or(default_keyspace),
            name,
            *if_exists,
        ),
        Statement::CreateType(c) => create_type(schema, default_keyspace, c),
        Statement::AlterType(a) => alter_type(schema, default_keyspace, a),
        Statement::DropType {
            keyspace,
            name,
            if_exists,
        } => drop_type(
            schema,
            keyspace.as_deref().unwrap_or(default_keyspace),
            name,
            *if_exists,
        ),
        Statement::CreateView(c) => create_view(schema, default_keyspace, c),
        Statement::DropView { view, if_exists } => {
            drop_view(schema, default_keyspace, view, *if_exists)
        }
        other => Err(CassandraError::Unsupported(format!(
            "statement is not a schema change: {other:?}"
        ))),
    }
}

// ---------------------------------------------------------------------------
// Keyspaces
// ---------------------------------------------------------------------------

fn create_keyspace(schema: &mut Schema, c: &CreateKeyspace) -> Result<DdlOutcome> {
    let name = c.name.to_ascii_lowercase();
    validate_identifier(&name)?;
    if schema.keyspace_exists(&name) {
        if c.if_not_exists {
            return Ok(DdlOutcome {
                result: Some(ExecResult::Void),
                ..DdlOutcome::default()
            });
        }
        return Err(SchemaError::KeyspaceExists(name).into());
    }
    let replication = ReplicationStrategy::parse(&c.replication)?;
    if let ReplicationStrategy::Unsupported { class } = &replication {
        return Err(CassandraError::Invalid(format!(
            "Replication strategy {class} is not supported"
        )));
    }
    let version = schema.bump();
    schema.keyspaces.insert(
        name.clone(),
        Keyspace {
            name: name.clone(),
            replication,
            durable_writes: c.durable_writes,
            tables: BTreeMap::new(),
            types: BTreeMap::new(),
            schema_version: version,
        },
    );
    Ok(DdlOutcome {
        result: Some(ExecResult::SchemaChange(vec![SchemaChange {
            change: ChangeType::Created,
            target: SchemaTarget::Keyspace,
            keyspace: name,
            object: String::new(),
        }])),
        schema_changed: true,
        ..DdlOutcome::default()
    })
}

fn alter_keyspace(schema: &mut Schema, a: &crate::ast::AlterKeyspace) -> Result<DdlOutcome> {
    let name = a.name.to_ascii_lowercase();
    let Some(keyspace) = schema.keyspace_mut(&name) else {
        return Err(SchemaError::KeyspaceNotFound(name).into());
    };
    if let Some(replication) = &a.replication {
        let strategy = ReplicationStrategy::parse(replication)?;
        if let ReplicationStrategy::Unsupported { class } = &strategy {
            return Err(CassandraError::Invalid(format!(
                "Replication strategy {class} is not supported"
            )));
        }
        keyspace.replication = strategy;
    }
    if let Some(durable_writes) = a.durable_writes {
        keyspace.durable_writes = durable_writes;
    }
    let version = schema.bump();
    if let Some(keyspace) = schema.keyspace_mut(&name) {
        keyspace.schema_version = version;
    }
    Ok(DdlOutcome {
        result: Some(ExecResult::SchemaChange(vec![SchemaChange {
            change: ChangeType::Updated,
            target: SchemaTarget::Keyspace,
            keyspace: name,
            object: String::new(),
        }])),
        schema_changed: true,
        ..DdlOutcome::default()
    })
}

fn drop_keyspace(schema: &mut Schema, name: &str, if_exists: bool) -> Result<DdlOutcome> {
    let name = name.to_ascii_lowercase();
    refuse_system_keyspace(&name)?;
    let Some(keyspace) = schema.keyspaces.remove(&name) else {
        if if_exists {
            return Ok(DdlOutcome {
                result: Some(ExecResult::Void),
                ..DdlOutcome::default()
            });
        }
        return Err(SchemaError::KeyspaceNotFound(name).into());
    };
    schema.bump();
    let dropped = keyspace
        .tables
        .keys()
        .map(|table| (name.clone(), table.clone()))
        .collect();
    Ok(DdlOutcome {
        result: Some(ExecResult::SchemaChange(vec![SchemaChange {
            change: ChangeType::Dropped,
            target: SchemaTarget::Keyspace,
            keyspace: name,
            object: String::new(),
        }])),
        dropped_tables: dropped,
        schema_changed: true,
        ..DdlOutcome::default()
    })
}

// ---------------------------------------------------------------------------
// Tables
// ---------------------------------------------------------------------------

fn create_table(
    schema: &mut Schema,
    default_keyspace: &str,
    c: &CreateTable,
) -> Result<DdlOutcome> {
    let keyspace = resolve_keyspace_name(&c.table, default_keyspace)?;
    refuse_system_keyspace(&keyspace)?;
    if schema.keyspace(&keyspace).is_none() {
        return Err(SchemaError::KeyspaceNotFound(keyspace).into());
    }
    let name = c.table.name.to_ascii_lowercase();
    if schema.table(&keyspace, &name).is_some() {
        if c.if_not_exists {
            return Ok(DdlOutcome {
                result: Some(ExecResult::Void),
                ..DdlOutcome::default()
            });
        }
        return Err(SchemaError::TableExists(keyspace, name).into());
    }
    let mut partition_key = c.partition_key.clone();
    let clustering_key = c.clustering_key.clone();
    let mut columns = Vec::with_capacity(c.columns.len());
    for definition in &c.columns {
        let ty = schema.resolve_type(&keyspace, &definition.ty)?;
        if definition.kind == ColumnKindAst::PrimaryKey
            && !partition_key.contains(&definition.name)
        {
            partition_key.push(definition.name.clone());
        }
        let kind = match definition.kind {
            ColumnKindAst::Regular => ColumnKind::Regular,
            ColumnKindAst::Static => ColumnKind::Static,
            ColumnKindAst::PrimaryKey => ColumnKind::PartitionKey,
        };
        columns.push(Column {
            name: definition.name.clone(),
            ty,
            kind,
            position: -1,
        });
    }
    let clustering_order = c
        .clustering_order
        .iter()
        .map(|(column, asc)| {
            (
                column.clone(),
                if *asc {
                    ClusteringOrder::Asc
                } else {
                    ClusteringOrder::Desc
                },
            )
        })
        .collect();
    let definition = TableDefinition {
        keyspace: keyspace.clone(),
        name: name.clone(),
        columns,
        partition_key,
        clustering_key,
        clustering_order,
        options: options_from(&c.options),
        compact_storage: c.compact_storage,
    };
    let mut table = definition.validate(Uuid::new_v4())?;
    table.schema_version = schema.bump();
    schema
        .keyspace_mut(&keyspace)
        .expect("keyspace existence checked")
        .tables
        .insert(name.clone(), table);
    Ok(DdlOutcome {
        result: Some(ExecResult::SchemaChange(vec![SchemaChange {
            change: ChangeType::Created,
            target: SchemaTarget::Table,
            keyspace: keyspace.clone(),
            object: name.clone(),
        }])),
        created_tables: vec![(keyspace, name)],
        schema_changed: true,
        ..DdlOutcome::default()
    })
}

fn alter_table(
    schema: &mut Schema,
    default_keyspace: &str,
    a: &crate::ast::AlterTable,
) -> Result<DdlOutcome> {
    let keyspace = resolve_keyspace_name(&a.table, default_keyspace)?;
    refuse_system_keyspace(&keyspace)?;
    let name = a.table.name.to_ascii_lowercase();
    let mut table = schema
        .table(&keyspace, &name)
        .cloned()
        .ok_or_else(|| SchemaError::TableNotFound(keyspace.clone(), name.clone()))?;
    match &a.op {
        AlterTableOp::Add(columns) => {
            for definition in columns {
                if table.column(&definition.name).is_some() {
                    return Err(CassandraError::Invalid(format!(
                        "Invalid column name {} because it conflicts with an existing column",
                        definition.name
                    )));
                }
                let ty = schema.resolve_type(&keyspace, &definition.ty)?;
                if table.has_counter() && definition.kind != ColumnKindAst::Static && !ty.is_counter()
                {
                    return Err(CassandraError::Invalid(
                        "Cannot add a non counter column to a counter table".into(),
                    ));
                }
                let kind = match definition.kind {
                    ColumnKindAst::Regular => ColumnKind::Regular,
                    ColumnKindAst::Static => ColumnKind::Static,
                    ColumnKindAst::PrimaryKey => {
                        return Err(CassandraError::Invalid(
                            "Cannot add a PRIMARY KEY column".into(),
                        ))
                    }
                };
                if kind == ColumnKind::Static && table.clustering_key.is_empty() {
                    return Err(CassandraError::Invalid(
                        "Static columns are only useful (and thus allowed) if the table has at least one clustering column".into(),
                    ));
                }
                table.columns.push(Column {
                    name: definition.name.clone(),
                    ty,
                    kind,
                    position: -1,
                });
            }
        }
        AlterTableOp::Drop(columns) => {
            for column in columns {
                let Some(existing) = table.column(column) else {
                    return Err(SchemaError::ColumnNotFound(column.clone()).into());
                };
                if existing.is_primary_key() {
                    return Err(CassandraError::Invalid(format!(
                        "Cannot drop PRIMARY KEY column {column}"
                    )));
                }
                if table.indexes.values().any(|index| index.column == *column) {
                    return Err(CassandraError::Invalid(format!(
                        "Cannot drop column {column} because it is indexed"
                    )));
                }
                if table
                    .views
                    .values()
                    .any(|view| view.columns.contains(column) || view.where_clause.contains(column))
                {
                    return Err(CassandraError::Invalid(format!(
                        "Cannot drop column {column} because a materialized view depends on it"
                    )));
                }
                table.columns.retain(|c| c.name != *column);
            }
        }
        AlterTableOp::Rename(pairs) => {
            for (from, to) in pairs {
                if table.column(to).is_some() {
                    return Err(CassandraError::Invalid(format!(
                        "Cannot rename column {from} to {to}: the name already exists"
                    )));
                }
                if table
                    .views
                    .values()
                    .any(|view| view.columns.contains(from) || view.where_clause.contains(from))
                {
                    return Err(CassandraError::Unsupported(format!(
                        "Cannot rename column {from} while a materialized view references it"
                    )));
                }
                let Some(column) = table.columns.iter_mut().find(|c| c.name == *from) else {
                    return Err(SchemaError::ColumnNotFound(from.clone()).into());
                };
                column.name = to.clone();
                for key in table.partition_key.iter_mut().chain(table.clustering_key.iter_mut()) {
                    if *key == *from {
                        *key = to.clone();
                    }
                }
                if let Some(order) = table.clustering_order.remove(from) {
                    table.clustering_order.insert(to.clone(), order);
                }
                for index in table.indexes.values_mut() {
                    if index.column == *from {
                        index.column = to.clone();
                    }
                }
            }
        }
        AlterTableOp::With(options) => {
            apply_options(&mut table.options, options);
        }
    }
    table.schema_version = schema.bump();
    schema
        .table_mut(&keyspace, &name)
        .expect("table existence checked")
        .clone_from(&table);
    Ok(DdlOutcome {
        result: Some(ExecResult::SchemaChange(vec![SchemaChange {
            change: ChangeType::Updated,
            target: SchemaTarget::Table,
            keyspace,
            object: name,
        }])),
        schema_changed: true,
        ..DdlOutcome::default()
    })
}

fn drop_table(
    schema: &mut Schema,
    default_keyspace: &str,
    table: &TableRef,
    if_exists: bool,
) -> Result<DdlOutcome> {
    let keyspace = resolve_keyspace_name(table, default_keyspace)?;
    refuse_system_keyspace(&keyspace)?;
    let name = table.name.to_ascii_lowercase();
    let Some(existing) = schema.keyspace_mut(&keyspace) else {
        return Err(SchemaError::KeyspaceNotFound(keyspace).into());
    };
    if existing.tables.remove(&name).is_none() {
        if if_exists {
            return Ok(DdlOutcome {
                result: Some(ExecResult::Void),
                ..DdlOutcome::default()
            });
        }
        return Err(SchemaError::TableNotFound(keyspace, name).into());
    }
    schema.bump();
    Ok(DdlOutcome {
        result: Some(ExecResult::SchemaChange(vec![SchemaChange {
            change: ChangeType::Dropped,
            target: SchemaTarget::Table,
            keyspace: keyspace.clone(),
            object: name.clone(),
        }])),
        dropped_tables: vec![(keyspace, name)],
        schema_changed: true,
        ..DdlOutcome::default()
    })
}

fn truncate_table(
    schema: &mut Schema,
    default_keyspace: &str,
    table: &TableRef,
) -> Result<DdlOutcome> {
    let keyspace = resolve_keyspace_name(table, default_keyspace)?;
    let name = table.name.to_ascii_lowercase();
    if schema.table(&keyspace, &name).is_none() {
        return Err(SchemaError::TableNotFound(keyspace, name).into());
    }
    Ok(DdlOutcome {
        result: Some(ExecResult::Void),
        truncated: vec![(keyspace, name)],
        ..DdlOutcome::default()
    })
}

// ---------------------------------------------------------------------------
// Indexes
// ---------------------------------------------------------------------------

fn create_index(
    schema: &mut Schema,
    default_keyspace: &str,
    c: &CreateIndex,
) -> Result<DdlOutcome> {
    let keyspace = resolve_keyspace_name(&c.table, default_keyspace)?;
    refuse_system_keyspace(&keyspace)?;
    let table_name = c.table.name.to_ascii_lowercase();
    let mut table = schema
        .table(&keyspace, &table_name)
        .cloned()
        .ok_or_else(|| SchemaError::TableNotFound(keyspace.clone(), table_name.clone()))?;
    let column = table
        .column(&c.column)
        .ok_or_else(|| SchemaError::ColumnNotFound(c.column.clone()))?;
    if !column.ty.is_indexable() {
        return Err(CassandraError::Invalid(format!(
            "Cannot index column {} of type {}",
            c.column,
            column.ty.cql_name()
        )));
    }
    let (column, kind) = match &c.target {
        IndexTarget::Column => (c.column.clone(), "COMPOSITES".to_string()),
        IndexTarget::Keys(name) => (name.clone(), "KEYS".to_string()),
        IndexTarget::Values(name) => (name.clone(), "VALUES".to_string()),
        IndexTarget::Entries(name) => (name.clone(), "ENTRIES".to_string()),
        IndexTarget::Full(name) => (name.clone(), "FULL".to_string()),
    };
    if !matches!(&c.target, IndexTarget::Column) && table.column(&column).is_none() {
        return Err(SchemaError::ColumnNotFound(column).into());
    }
    let name = c
        .name
        .clone()
        .unwrap_or_else(|| format!("{}_{}_idx", table.name, column))
        .to_ascii_lowercase();
    if table.indexes.contains_key(&name) {
        if c.if_not_exists {
            return Ok(DdlOutcome {
                result: Some(ExecResult::Void),
                ..DdlOutcome::default()
            });
        }
        return Err(SchemaError::IndexExists(name).into());
    }
    if table
        .indexes
        .values()
        .any(|index| index.column == column && index.kind == kind)
        && c.if_not_exists
    {
        return Ok(DdlOutcome {
            result: Some(ExecResult::Void),
            ..DdlOutcome::default()
        });
    }
    table.indexes.insert(
        name.clone(),
        Index {
            name: name.clone(),
            column,
            kind,
            options: c.options.clone(),
        },
    );
    table.schema_version = schema.bump();
    schema
        .table_mut(&keyspace, &table_name)
        .expect("table existence checked")
        .clone_from(&table);
    Ok(DdlOutcome {
        result: Some(ExecResult::SchemaChange(vec![SchemaChange {
            change: ChangeType::Created,
            target: SchemaTarget::Table,
            keyspace,
            object: format!("{table_name}.{name}"),
        }])),
        schema_changed: true,
        ..DdlOutcome::default()
    })
}

fn drop_index(
    schema: &mut Schema,
    keyspace: &str,
    name: &str,
    if_exists: bool,
) -> Result<DdlOutcome> {
    let keyspace_name = keyspace.to_ascii_lowercase();
    let name = name.to_ascii_lowercase();
    let Some(entry) = schema.keyspace(&keyspace_name) else {
        return Err(SchemaError::KeyspaceNotFound(keyspace_name).into());
    };
    let Some(table_name) = entry
        .tables
        .values()
        .find(|table| table.indexes.contains_key(&name))
        .map(|table| table.name.clone())
    else {
        if if_exists {
            return Ok(DdlOutcome {
                result: Some(ExecResult::Void),
                ..DdlOutcome::default()
            });
        }
        return Err(CassandraError::Invalid(format!("Index {name} does not exist")));
    };
    let version = schema.bump();
    if let Some(table) = schema.table_mut(&keyspace_name, &table_name) {
        table.indexes.remove(&name);
        table.schema_version = version;
    }
    Ok(DdlOutcome {
        result: Some(ExecResult::SchemaChange(vec![SchemaChange {
            change: ChangeType::Dropped,
            target: SchemaTarget::Table,
            keyspace: keyspace_name,
            object: name,
        }])),
        schema_changed: true,
        ..DdlOutcome::default()
    })
}

// ---------------------------------------------------------------------------
// User-defined types
// ---------------------------------------------------------------------------

fn create_type(
    schema: &mut Schema,
    default_keyspace: &str,
    c: &CreateType,
) -> Result<DdlOutcome> {
    let keyspace = c
        .keyspace
        .clone()
        .unwrap_or_else(|| default_keyspace.to_string())
        .to_ascii_lowercase();
    refuse_system_keyspace(&keyspace)?;
    let Some(entry) = schema.keyspace(&keyspace) else {
        return Err(SchemaError::KeyspaceNotFound(keyspace).into());
    };
    let name = c.name.to_ascii_lowercase();
    if entry.types.contains_key(&name) {
        if c.if_not_exists {
            return Ok(DdlOutcome {
                result: Some(ExecResult::Void),
                ..DdlOutcome::default()
            });
        }
        return Err(CassandraError::Invalid(format!(
            "Type {keyspace}.{name} already exists"
        )));
    }
    let mut fields = Vec::with_capacity(c.fields.len());
    for (field, declared) in &c.fields {
        let ty = schema.resolve_type(&keyspace, declared)?;
        fields.push((field.to_ascii_lowercase(), ty));
    }
    if let Some(entry) = schema.keyspace_mut(&keyspace) {
        entry.types.insert(
            name.clone(),
            Udt {
                name: name.clone(),
                fields,
                frozen: false,
            },
        );
    }
    let version = schema.bump();
    if let Some(entry) = schema.keyspace_mut(&keyspace) {
        entry.schema_version = version;
    }
    Ok(DdlOutcome {
        result: Some(ExecResult::SchemaChange(vec![SchemaChange {
            change: ChangeType::Created,
            target: SchemaTarget::Type,
            keyspace,
            object: name,
        }])),
        schema_changed: true,
        ..DdlOutcome::default()
    })
}

fn alter_type(
    schema: &mut Schema,
    default_keyspace: &str,
    a: &AlterType,
) -> Result<DdlOutcome> {
    let keyspace = a
        .keyspace
        .clone()
        .unwrap_or_else(|| default_keyspace.to_string())
        .to_ascii_lowercase();
    refuse_system_keyspace(&keyspace)?;
    let name = a.name.to_ascii_lowercase();
    let Some(entry) = schema.keyspace(&keyspace) else {
        return Err(SchemaError::KeyspaceNotFound(keyspace).into());
    };
    let Some(udt) = entry.types.get(&name).cloned() else {
        return Err(CassandraError::Invalid(format!(
            "Type {keyspace}.{name} does not exist"
        )));
    };
    let mut fields = udt.fields.clone();
    for (field, declared) in &a.add {
        if fields.iter().any(|(existing, _)| existing == field) {
            return Err(CassandraError::Invalid(format!(
                "Field {field} already exists in type {name}"
            )));
        }
        fields.push((field.clone(), schema.resolve_type(&keyspace, declared)?));
    }
    for (from, to) in &a.rename {
        let Some(position) = fields.iter().position(|(field, _)| field == from) else {
            return Err(CassandraError::Invalid(format!(
                "Field {from} does not exist in type {name}"
            )));
        };
        if fields.iter().any(|(field, _)| field == to) {
            return Err(CassandraError::Invalid(format!(
                "Field {to} already exists in type {name}"
            )));
        }
        fields[position].0 = to.clone();
    }
    if let Some(entry) = schema.keyspace_mut(&keyspace) {
        if let Some(udt) = entry.types.get_mut(&name) {
            udt.fields = fields.clone();
        }
    }
    // Column domains embed UDT fields; refresh every column that uses the type.
    refresh_udt_columns(schema, &keyspace, &name, &fields);
    let version = schema.bump();
    if let Some(entry) = schema.keyspace_mut(&keyspace) {
        entry.schema_version = version;
    }
    Ok(DdlOutcome {
        result: Some(ExecResult::SchemaChange(vec![SchemaChange {
            change: ChangeType::Updated,
            target: SchemaTarget::Type,
            keyspace,
            object: name,
        }])),
        schema_changed: true,
        ..DdlOutcome::default()
    })
}

fn drop_type(
    schema: &mut Schema,
    keyspace: &str,
    name: &str,
    if_exists: bool,
) -> Result<DdlOutcome> {
    let keyspace = keyspace.to_ascii_lowercase();
    refuse_system_keyspace(&keyspace)?;
    let name = name.to_ascii_lowercase();
    let Some(entry) = schema.keyspace(&keyspace) else {
        return Err(SchemaError::KeyspaceNotFound(keyspace).into());
    };
    if !entry.types.contains_key(&name) {
        if if_exists {
            return Ok(DdlOutcome {
                result: Some(ExecResult::Void),
                ..DdlOutcome::default()
            });
        }
        return Err(CassandraError::Invalid(format!(
            "Type {keyspace}.{name} does not exist"
        )));
    }
    if let Some((table, column)) = entry
        .tables
        .values()
        .find_map(|table| {
            table
                .columns
                .iter()
                .find(|column| type_uses_udt(&column.ty, &name))
                .map(|column| (table.name.clone(), column.name.clone()))
        })
    {
        return Err(CassandraError::Invalid(format!(
            "Cannot drop type {name} because column {}.{} uses it",
            table, column
        )));
    }
    if let Some(entry) = schema.keyspace_mut(&keyspace) {
        entry.types.remove(&name);
    }
    let version = schema.bump();
    if let Some(entry) = schema.keyspace_mut(&keyspace) {
        entry.schema_version = version;
    }
    Ok(DdlOutcome {
        result: Some(ExecResult::SchemaChange(vec![SchemaChange {
            change: ChangeType::Dropped,
            target: SchemaTarget::Type,
            keyspace,
            object: name,
        }])),
        schema_changed: true,
        ..DdlOutcome::default()
    })
}

fn refresh_udt_columns(
    schema: &mut Schema,
    keyspace: &str,
    name: &str,
    fields: &[(String, CqlType)],
) {
    let Some(entry) = schema.keyspace_mut(keyspace) else {
        return;
    };
    for table in entry.tables.values_mut() {
        let mut changed = false;
        for column in table.columns.iter_mut() {
            if rewrite_udt(&mut column.ty, name, fields) {
                changed = true;
            }
        }
        if changed {
            table.schema_version = Uuid::new_v4();
        }
    }
}

fn rewrite_udt(ty: &mut CqlType, name: &str, fields: &[(String, CqlType)]) -> bool {
    match ty {
        CqlType::Udt {
            name: udt_name,
            fields: current,
            ..
        } if udt_name.eq_ignore_ascii_case(name) => {
            *current = fields.to_vec();
            true
        }
        CqlType::List(inner) | CqlType::Set(inner) | CqlType::Frozen(inner) => {
            rewrite_udt(inner, name, fields)
        }
        CqlType::Map(key, value) => {
            rewrite_udt(key, name, fields) | rewrite_udt(value, name, fields)
        }
        CqlType::Tuple(types) => {
            let mut changed = false;
            for ty in types {
                changed |= rewrite_udt(ty, name, fields);
            }
            changed
        }
        _ => false,
    }
}

fn type_uses_udt(ty: &CqlType, name: &str) -> bool {
    match ty {
        CqlType::Udt {
            name: udt_name, ..
        } => udt_name.eq_ignore_ascii_case(name),
        CqlType::List(inner) | CqlType::Set(inner) | CqlType::Frozen(inner) => {
            type_uses_udt(inner, name)
        }
        CqlType::Map(key, value) => type_uses_udt(key, name) || type_uses_udt(value, name),
        CqlType::Tuple(types) => types.iter().any(|ty| type_uses_udt(ty, name)),
        _ => false,
    }
}

// ---------------------------------------------------------------------------
// Materialized views
// ---------------------------------------------------------------------------

fn create_view(
    schema: &mut Schema,
    default_keyspace: &str,
    c: &CreateView,
) -> Result<DdlOutcome> {
    let keyspace = resolve_keyspace_name(&c.base, default_keyspace)?;
    refuse_system_keyspace(&keyspace)?;
    let base_name = c.base.name.to_ascii_lowercase();
    let base = schema
        .table(&keyspace, &base_name)
        .cloned()
        .ok_or_else(|| SchemaError::TableNotFound(keyspace.clone(), base_name.clone()))?;
    let view_name = c.view.name.to_ascii_lowercase();
    if let Some(view_keyspace) = &c.view.keyspace {
        if !view_keyspace.eq_ignore_ascii_case(&keyspace) {
            return Err(CassandraError::Invalid(
                "Materialized view must be in the same keyspace as its base table".into(),
            ));
        }
    }
    if base.views.contains_key(&view_name) {
        if c.if_not_exists {
            return Ok(DdlOutcome {
                result: Some(ExecResult::Void),
                ..DdlOutcome::default()
            });
        }
        return Err(SchemaError::ViewExists(view_name).into());
    }
    if schema.table(&keyspace, &view_name).is_some() {
        return Err(CassandraError::Invalid(format!(
            "Materialized view {view_name} conflicts with an existing table"
        )));
    }
    let mut columns = Vec::new();
    for item in &c.columns {
        match item {
            SelectItem::All => {
                columns.extend(base.columns.iter().map(|column| column.name.clone()));
            }
            SelectItem::Column(name) => columns.push(name.clone()),
            other => {
                return Err(CassandraError::Unsupported(format!(
                    "Materialized view {view_name} may only select plain columns, got {other:?}"
                )))
            }
        }
    }
    columns.dedup();
    for name in base.primary_key_names() {
        if !columns.contains(&name) {
            return Err(CassandraError::Invalid(format!(
                "Materialized view {view_name} must select the base primary key column {name}"
            )));
        }
    }
    if c.partition_key != base.partition_key {
        return Err(CassandraError::Unsupported(format!(
            "Materialized view {view_name} re-keys the partition; only views that keep the base partition key are supported"
        )));
    }
    let view_key: Vec<String> = c
        .partition_key
        .iter()
        .chain(c.clustering_key.iter())
        .cloned()
        .collect();
    for name in base.clustering_key.clone() {
        if !view_key.contains(&name) {
            return Err(CassandraError::Invalid(format!(
                "Materialized view {view_name} must include the base clustering column {name} in its primary key"
            )));
        }
    }
    for name in &view_key {
        if base.column(name).is_none() {
            return Err(SchemaError::ColumnNotFound(name.clone()).into());
        }
        if !columns.contains(name) {
            return Err(CassandraError::Invalid(format!(
                "Materialized view {view_name} primary key column {name} is not selected"
            )));
        }
    }
    if c.where_clause.is_empty() {
        return Err(CassandraError::Invalid(format!(
            "Materialized view {view_name} requires a WHERE clause"
        )));
    }
    let view = MaterializedView {
        name: view_name.clone(),
        base_table: base_name.clone(),
        partition_key: c.partition_key.clone(),
        clustering_key: c.clustering_key.clone(),
        columns,
        where_clause: relations_to_cql(&c.where_clause),
    };
    let version = schema.bump();
    if let Some(table) = schema.table_mut(&keyspace, &base_name) {
        table.views.insert(view_name.clone(), view);
        table.schema_version = version;
    }
    Ok(DdlOutcome {
        result: Some(ExecResult::SchemaChange(vec![SchemaChange {
            change: ChangeType::Created,
            target: SchemaTarget::Table,
            keyspace,
            object: view_name,
        }])),
        schema_changed: true,
        ..DdlOutcome::default()
    })
}

fn drop_view(
    schema: &mut Schema,
    default_keyspace: &str,
    view: &TableRef,
    if_exists: bool,
) -> Result<DdlOutcome> {
    let keyspace = resolve_keyspace_name(view, default_keyspace)?;
    refuse_system_keyspace(&keyspace)?;
    let name = view.name.to_ascii_lowercase();
    if let Some(entry) = schema.keyspace(&keyspace) {
        if let Some(table) = entry.tables.values().find(|table| table.views.contains_key(&name)) {
            let table_name = table.name.clone();
            let version = schema.bump();
            if let Some(table) = schema.table_mut(&keyspace, &table_name) {
                table.views.remove(&name);
                table.schema_version = version;
            }
            return Ok(DdlOutcome {
                result: Some(ExecResult::SchemaChange(vec![SchemaChange {
                    change: ChangeType::Dropped,
                    target: SchemaTarget::Table,
                    keyspace,
                    object: name,
                }])),
                schema_changed: true,
                ..DdlOutcome::default()
            });
        }
    }
    if if_exists {
        return Ok(DdlOutcome {
            result: Some(ExecResult::Void),
            ..DdlOutcome::default()
        });
    }
    Err(CassandraError::Invalid(format!(
        "Materialized view {name} does not exist"
    )))
}

// ---------------------------------------------------------------------------
// Helpers
// ---------------------------------------------------------------------------

fn resolve_keyspace_name(table: &TableRef, default_keyspace: &str) -> Result<String> {
    match &table.keyspace {
        Some(keyspace) => Ok(keyspace.to_ascii_lowercase()),
        None if default_keyspace.is_empty() => Err(CassandraError::Invalid(
            "No keyspace has been specified".into(),
        )),
        None => Ok(default_keyspace.to_ascii_lowercase()),
    }
}

fn refuse_system_keyspace(keyspace: &str) -> Result<()> {
    if matches!(
        keyspace,
        "system" | "system_schema" | "system_auth" | "system_distributed" | "system_traces"
    ) {
        return Err(CassandraError::Unauthorized(format!(
            "Cannot modify system keyspace {keyspace}"
        )));
    }
    Ok(())
}

fn validate_identifier(name: &str) -> Result<()> {
    let mut chars = name.chars();
    match chars.next() {
        Some(c) if c.is_ascii_alphabetic() => {}
        _ => {
            return Err(CassandraError::Invalid(format!(
                "\"{name}\" is not a valid name: it must begin with a letter"
            )))
        }
    }
    if !name
        .chars()
        .all(|c| c.is_ascii_alphanumeric() || c == '_')
    {
        return Err(CassandraError::Invalid(format!(
            "\"{name}\" is not a valid name: only letters, digits and underscores are allowed"
        )));
    }
    Ok(())
}

/// Build table options from `WITH` clauses.
pub(super) fn options_from(options: &BTreeMap<String, String>) -> TableOptions {
    let mut out = TableOptions::default();
    apply_options(&mut out, options);
    out
}

fn apply_options(target: &mut TableOptions, options: &BTreeMap<String, String>) {
    for (key, value) in options {
        match key.to_ascii_lowercase().as_str() {
            "comment" => target.comment = value.clone(),
            "gc_grace_seconds" => {
                if let Ok(seconds) = value.parse() {
                    target.gc_grace_seconds = seconds;
                }
            }
            "default_time_to_live" | "default_ttl" => {
                if let Ok(seconds) = value.parse() {
                    target.default_ttl = seconds;
                }
            }
            "bloom_filter_fp_chance" => {
                if let Ok(chance) = value.parse() {
                    target.bloom_filter_fp_chance = chance;
                }
            }
            "compaction" => {
                let parsed = parse_inline_options(value);
                if parsed.is_empty() {
                    let mut map = BTreeMap::new();
                    map.insert("class".to_string(), value.clone());
                    target.compaction = CompactionStrategy::from_options(&map);
                } else {
                    target.compaction = CompactionStrategy::from_options(&parsed);
                }
            }
            "compression" => {
                target.compression = if value.trim_start().starts_with('{') {
                    value.clone()
                } else {
                    format!("{{'class': '{value}'}}")
                };
            }
            "caching" => target.caching = parse_inline_options(value),
            "read_repair_chance" => {
                if let Ok(chance) = value.parse() {
                    target.read_repair_chance = chance;
                }
            }
            "dclocal_read_repair_chance" => {
                if let Ok(chance) = value.parse() {
                    target.dclocal_read_repair_chance = chance;
                }
            }
            "speculative_retry" => target.speculative_retry = value.clone(),
            other => {
                target
                    .additional
                    .insert(other.to_string(), value.clone());
            }
        }
    }
}

/// Parse a Cassandra inline option map (`{'class': 'X', 'rf': '3'}`).
pub fn parse_inline_options(text: &str) -> BTreeMap<String, String> {
    let mut out = BTreeMap::new();
    let trimmed = text.trim().trim_start_matches('{').trim_end_matches('}');
    for part in split_top_level(trimmed, ',') {
        let Some((key, value)) = part.split_once(':') else {
            continue;
        };
        let key = key.trim().trim_matches('\'').trim_matches('"').to_string();
        let value = value.trim().trim_matches('\'').trim_matches('"').to_string();
        if !key.is_empty() {
            out.insert(key, value);
        }
    }
    out
}

/// Public alias used by the system tables and the admin API.
pub fn parse_inline_options_public(text: &str) -> BTreeMap<String, String> {
    parse_inline_options(text)
}

/// Render a `WHERE` clause back to CQL (materialized view filters).
pub fn relations_to_cql(relations: &[Relation]) -> String {
    relations
        .iter()
        .map(|relation| {
            if relation.token {
                format!(
                    "token({}) {} {}",
                    relation.column,
                    relation.op.symbol(),
                    expr_to_cql(&relation.value)
                )
            } else if relation.op == CompareOp::In {
                format!(
                    "{} IN ({})",
                    relation.column,
                    relation
                        .values
                        .iter()
                        .map(expr_to_cql)
                        .collect::<Vec<_>>()
                        .join(", ")
                )
            } else {
                format!(
                    "{} {} {}",
                    relation.column,
                    relation.op.symbol(),
                    expr_to_cql(&relation.value)
                )
            }
        })
        .collect::<Vec<_>>()
        .join(" AND ")
}

/// Render one expression as a CQL literal.
pub fn expr_to_cql(expr: &Expr) -> String {
    match expr {
        Expr::Text(text) => format!("'{}'", text.replace('\'', "''")),
        Expr::Bare(text) => text.clone(),
        Expr::Blob(bytes) => {
            let mut out = String::from("0x");
            for byte in bytes {
                use std::fmt::Write as _;
                let _ = write!(out, "{byte:02x}");
            }
            out
        }
        Expr::Null => "NULL".into(),
        Expr::BindMarker { position, .. } => format!("?{position}"),
        Expr::List(items) => format!(
            "[{}]",
            items.iter().map(expr_to_cql).collect::<Vec<_>>().join(", ")
        ),
        Expr::Set(items) => format!(
            "{{{}}}",
            items.iter().map(expr_to_cql).collect::<Vec<_>>().join(", ")
        ),
        Expr::Map(entries) => format!(
            "{{{}}}",
            entries
                .iter()
                .map(|(k, v)| format!("{}: {}", expr_to_cql(k), expr_to_cql(v)))
                .collect::<Vec<_>>()
                .join(", ")
        ),
        Expr::Tuple(items) => format!(
            "({})",
            items.iter().map(expr_to_cql).collect::<Vec<_>>().join(", ")
        ),
        Expr::Udt(fields) => format!(
            "{{{}}}",
            fields
                .iter()
                .map(|(name, value)| format!("{name}: {}", expr_to_cql(value)))
                .collect::<Vec<_>>()
                .join(", ")
        ),
        Expr::Unary { op, expr } => format!("{op}{}", expr_to_cql(expr)),
        Expr::Binary { op, left, right } => {
            let symbol = match op {
                BinOp::Add => "+",
                BinOp::Sub => "-",
                BinOp::Mul => "*",
                BinOp::Div => "/",
                BinOp::Mod => "%",
            };
            format!("{} {symbol} {}", expr_to_cql(left), expr_to_cql(right))
        }
        Expr::Function { name, args } => format!(
            "{}({})",
            name,
            args.iter().map(expr_to_cql).collect::<Vec<_>>().join(", ")
        ),
        Expr::Column(name) => name.clone(),
    }
}

/// Split on a separator at brace/bracket/paren depth zero, ignoring quoted
/// separators.
fn split_top_level(input: &str, separator: char) -> Vec<&str> {
    let mut out = Vec::new();
    let mut depth = 0i32;
    let mut quote: Option<char> = None;
    let mut start = 0usize;
    for (index, ch) in input.char_indices() {
        match quote {
            Some(q) if ch == q => quote = None,
            Some(_) => {}
            None => match ch {
                '\'' | '"' => quote = Some(ch),
                '{' | '[' | '(' => depth += 1,
                '}' | ']' | ')' => depth -= 1,
                ch if ch == separator && depth == 0 => {
                    out.push(&input[start..index]);
                    start = index + ch.len_utf8();
                }
                _ => {}
            },
        }
    }
    out.push(&input[start..]);
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn schema() -> Schema {
        let mut schema = Schema::new("test").with_system_keyspaces();
        let statement = crate::parser::parse(
            "CREATE KEYSPACE ks WITH replication = {'class': 'SimpleStrategy', 'replication_factor': 1}",
        )
        .expect("parse");
        apply_ddl(&mut schema, &statement, "").expect("keyspace");
        schema
    }

    fn apply(schema: &mut Schema, cql: &str) -> Result<DdlOutcome> {
        let statement = crate::parser::parse(cql).expect("parse");
        apply_ddl(schema, &statement, "ks")
    }

    #[test]
    fn creates_keyspace_and_table() {
        let mut schema = Schema::new("test").with_system_keyspaces();
        apply(
            &mut schema,
            "CREATE KEYSPACE ks WITH replication = {'class': 'SimpleStrategy', 'replication_factor': 3}",
        )
        .unwrap();
        let outcome = apply(
            &mut schema,
            "CREATE TABLE ks.users (id uuid PRIMARY KEY, name text, tags set<text>, at timestamp)",
        )
        .unwrap();
        assert_eq!(outcome.created_tables, vec![("ks".into(), "users".into())]);
        let table = schema.table("ks", "users").unwrap();
        assert_eq!(table.partition_key, vec!["id".to_string()]);
        assert_eq!(table.columns.len(), 4);
        assert_eq!(
            table.column("tags").unwrap().ty.cql_name(),
            "set<text>"
        );
    }

    #[test]
    fn create_table_is_idempotent_with_if_not_exists() {
        let mut schema = schema();
        apply(
            &mut schema,
            "CREATE TABLE ks.t (k text PRIMARY KEY, v int)",
        )
        .unwrap();
        let outcome = apply(
            &mut schema,
            "CREATE TABLE IF NOT EXISTS ks.t (k text PRIMARY KEY, v int)",
        )
        .unwrap();
        assert!(matches!(outcome.result, Some(ExecResult::Void)));
        assert!(schema.table("ks", "t").is_some());
    }

    #[test]
    fn alter_table_add_drop_and_options() {
        let mut schema = schema();
        apply(
            &mut schema,
            "CREATE TABLE ks.t (k text PRIMARY KEY, v int) WITH comment = 'hello'",
        )
        .unwrap();
        apply(&mut schema, "ALTER TABLE ks.t ADD w text").unwrap();
        assert!(schema.table("ks", "t").unwrap().column("w").is_some());
        apply(&mut schema, "ALTER TABLE ks.t DROP w").unwrap();
        assert!(schema.table("ks", "t").unwrap().column("w").is_none());
        apply(
            &mut schema,
            "ALTER TABLE ks.t WITH gc_grace_seconds = 3600",
        )
        .unwrap();
        assert_eq!(schema.table("ks", "t").unwrap().options.gc_grace_seconds, 3600);
    }

    #[test]
    fn indexes_types_and_views() {
        let mut schema = schema();
        apply(
            &mut schema,
            "CREATE TABLE ks.events (tenant text, id uuid, kind text, payload text, PRIMARY KEY (tenant, id))",
        )
        .unwrap();
        apply(&mut schema, "CREATE INDEX ON ks.events (kind)").unwrap();
        assert_eq!(
            schema.table("ks", "events").unwrap().indexes.len(),
            1
        );
        apply(
            &mut schema,
            "CREATE TYPE ks.address (street text, city text)",
        )
        .unwrap();
        apply(
            &mut schema,
            "CREATE MATERIALIZED VIEW ks.events_by_kind AS SELECT * FROM ks.events WHERE tenant IS NOT NULL AND id IS NOT NULL AND kind IS NOT NULL PRIMARY KEY (tenant, kind, id)",
        )
        .unwrap();
        let table = schema.table("ks", "events").unwrap();
        let view = table.views.get("events_by_kind").expect("view");
        assert_eq!(view.base_table, "events");
        assert!(view.where_clause.contains("tenant"));
    }

    #[test]
    fn refuses_rekeyed_views() {
        let mut schema = schema();
        apply(
            &mut schema,
            "CREATE TABLE ks.events (tenant text, id uuid, kind text, PRIMARY KEY (tenant, id))",
        )
        .unwrap();
        let error = apply(
            &mut schema,
            "CREATE MATERIALIZED VIEW ks.v AS SELECT * FROM ks.events WHERE kind IS NOT NULL AND id IS NOT NULL PRIMARY KEY (kind, id)",
        )
        .unwrap_err();
        assert!(matches!(error, CassandraError::Unsupported(_)));
    }

    #[test]
    fn inline_options_parse() {
        let options =
            parse_inline_options_public("{'class': 'LeveledCompactionStrategy', 'sstable_size': '160'}");
        assert_eq!(options.get("class").unwrap(), "LeveledCompactionStrategy");
        assert_eq!(options.get("sstable_size").unwrap(), "160");
        let rendered = relations_to_cql(&[Relation {
            column: "a".into(),
            op: CompareOp::Eq,
            value: Expr::Text("x".into()),
            values: Vec::new(),
            token: false,
            token_end: None,
        }]);
        assert_eq!(rendered, "a = 'x'");
    }
}
