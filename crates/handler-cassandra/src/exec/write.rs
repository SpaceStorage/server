//! CQL write path: `INSERT`, `UPDATE`, `DELETE` and `BATCH`.
//!
//! The executor never performs I/O of its own beyond reading the rows a
//! statement needs (LWT conditions, counter deltas, collection updates). It
//! returns [`WriteOutcome`] with the mutations the engine must make durable and
//! fan out to replicas, plus the statement's reply.

use super::*;

/// How the engine resolves `ExpectedVersion` for a successful LWT write.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LwtCompare {
    /// `UPDATE … IF EXISTS` (no column predicate).
    AnyPresent,
    /// `UPDATE … IF col = …` / conditional `DELETE`: exact version from `read_point`.
    ExactFromRead,
}

/// Mutations and the statement's reply, produced before anything is durable.
#[derive(Debug, Clone)]
pub struct WriteOutcome {
    pub mutations: Vec<Mutation>,
    pub result: ExecResult,
    /// Compare wired onto the commit request (LWT / phase-9 compare path).
    pub expected: Option<spacestorage_types::ExpectedVersion>,
    /// When set, the engine loads the compare from the commit service before dialing.
    pub lwt_compare: Option<LwtCompare>,
}

impl WriteOutcome {
    fn void() -> Self {
        Self {
            mutations: Vec::new(),
            result: ExecResult::Void,
            expected: None,
            lwt_compare: None,
        }
    }

    fn one(mutation: Mutation, result: ExecResult) -> Self {
        Self {
            mutations: vec![mutation],
            result,
            expected: None,
            lwt_compare: None,
        }
    }
}

impl<'a> Executor<'a> {
    /// Translate one write statement into durable mutations.
    pub fn prepare_write(&self, statement: &Statement) -> Result<WriteOutcome> {
        match statement {
            Statement::Insert(s) => self.insert(s),
            Statement::Update(s) => self.update(s),
            Statement::Delete(s) => self.delete(s),
            Statement::Batch(b) => self.batch(b),
            other => Err(CassandraError::Unsupported(format!(
                "statement does not write rows: {other:?}"
            ))),
        }
    }

    // -- shared helpers ----------------------------------------------------

    /// Materialise every live row of one partition.
    pub(super) fn rows_for(
        &self,
        table: &Table,
        pk: &BTreeMap<String, CqlValue>,
    ) -> Result<Vec<Row>> {
        let store = self.access.store(&table.keyspace, &table.name)?;
        let partition = keys::encode_partition_key(table, pk);
        let now = self.access.now_ms();
        match self
            .access
            .read_partition(&store, &partition, now, false)?
        {
            Some(part) => {
                self.access.on_partition_read(
                    &table.keyspace,
                    &table.name,
                    &partition,
                    &part,
                    self.consistency,
                )?;
                Ok(materialize(table, &partition, &part, now))
            }
            None => Ok(Vec::new()),
        }
    }

    /// Extract the complete primary key a write statement addresses.
    fn write_key(
        &self,
        table: &Table,
        relations: &[Relation],
    ) -> Result<BTreeMap<String, CqlValue>> {
        let keys = self.key_restrictions(table, relations)?;
        let mut out = BTreeMap::new();
        for name in table.partition_key.iter().chain(table.clustering_key.iter()) {
            if let Some(value) = keys.eq.get(name) {
                out.insert(name.clone(), value.clone());
                continue;
            }
            if keys.in_values.contains_key(name) {
                return Err(CassandraError::Invalid(format!(
                    "IN restrictions are not supported on column {name} of a write statement"
                )));
            }
            let what = if table.partition_key.contains(name) {
                "partition key"
            } else {
                "clustering key"
            };
            return Err(CassandraError::Invalid(format!(
                "Some {what} parts are missing: {name}"
            )));
        }
        Ok(out)
    }

    /// Encode one column value as the prototype's caller expects.
    fn push_value(
        &self,
        mutation: &mut Mutation,
        col: &Column,
        clustering: &[u8],
        path: Vec<u8>,
        value: &CqlValue,
        ts: i64,
        ttl: Option<i64>,
    ) -> Result<()> {
        let bytes = encode_value(&col.ty, value)?;
        let (key, is_static, expires) = cell_target(col, clustering, path, ttl);
        mutation.push(key, Cell::value(bytes, ts, expires), is_static);
        Ok(())
    }

    fn push_tombstone(
        &self,
        mutation: &mut Mutation,
        col: &Column,
        clustering: &[u8],
        path: Vec<u8>,
    ) -> Result<()> {
        let ts = mutation.timestamp;
        let (key, is_static, _) = cell_target(col, clustering, path, None);
        mutation.push(key, Cell::tombstone(ts, self.now), is_static);
        Ok(())
    }

    /// Whether every `IF` condition holds for the current row.
    fn conditions_hold(
        &self,
        table: &Table,
        row: Option<&Row>,
        conditions: &[Relation],
    ) -> Result<bool> {
        let Some(row) = row else {
            return Ok(false);
        };
        for relation in conditions {
            let column = table.column(&relation.column).ok_or_else(|| {
                CassandraError::Schema(crate::schema::SchemaError::ColumnNotFound(
                    relation.column.clone(),
                ))
            })?;
            let current = row.values.get(&relation.column);
            let expected = self.eval(&relation.value, &column.ty)?;
            let holds = match (current, expected.as_ref()) {
                (None, None) => relation.op == CompareOp::Eq,
                (Some(current), Some(expected)) => {
                    compare_holds(current.cmp_total(expected), relation.op)
                }
                _ => relation.op == CompareOp::Ne,
            };
            if !holds {
                return Ok(false);
            }
        }
        Ok(true)
    }

    /// `[applied]` result for a conditional statement.
    fn conditional_result(&self, table: &Table, applied: bool, row: Option<&Row>) -> ExecResult {
        let mut columns = vec![ColumnSpec::new("", "", "[applied]", CqlType::Boolean)];
        if !applied {
            if row.is_some() {
                for col in &table.columns {
                    columns.push(ColumnSpec::new(
                        &table.keyspace,
                        &table.name,
                        &col.name,
                        col.ty.clone(),
                    ));
                }
            }
        }
        let mut set = RowSet::empty(columns);
        let mut values = vec![Some(vec![u8::from(applied)])];
        if !applied {
            if let Some(row) = row {
                for col in &table.columns {
                    values.push(
                        row.values
                            .get(&col.name)
                            .and_then(|v| v.encode(&col.ty).ok()),
                    );
                }
            }
        }
        set.push_row(values);
        ExecResult::Rows(set)
    }

    fn row_matches_clustering(
        &self,
        table: &Table,
        row: &Row,
        keys: &KeyRestrictions,
    ) -> bool {
        for name in &table.clustering_key {
            if let Some(value) = keys.eq.get(name) {
                if row.values.get(name) != Some(value) {
                    return false;
                }
            } else if let Some(values) = keys.in_values.get(name) {
                if !values.iter().any(|v| row.values.get(name) == Some(v)) {
                    return false;
                }
            }
        }
        for (name, op, value) in &keys.range {
            let Some(current) = row.values.get(name) else {
                return false;
            };
            if !compare_holds(current.cmp_total(value), *op) {
                return false;
            }
        }
        true
    }

    /// Encoded clustering keys addressed by `=`/`IN` restrictions, when every
    /// clustering column is fully restricted.
    fn clustering_combinations(
        &self,
        table: &Table,
        keys: &KeyRestrictions,
    ) -> Result<Option<Vec<Vec<u8>>>> {
        let mut per_column: Vec<Vec<CqlValue>> = Vec::new();
        for name in &table.clustering_key {
            if let Some(value) = keys.eq.get(name) {
                per_column.push(vec![value.clone()]);
            } else if let Some(values) = keys.in_values.get(name) {
                if values.is_empty() {
                    return Ok(Some(Vec::new()));
                }
                per_column.push(values.clone());
            } else {
                return Ok(None);
            }
        }
        if per_column.is_empty() {
            return Ok(Some(vec![Vec::new()]));
        }
        let mut out = Vec::new();
        let mut idx = vec![0usize; per_column.len()];
        loop {
            let mut row = BTreeMap::new();
            for (i, name) in table.clustering_key.iter().enumerate() {
                row.insert(name.clone(), per_column[i][idx[i]].clone());
            }
            out.push(keys::encode_clustering(table, &row));
            let mut carry = true;
            for i in (0..idx.len()).rev() {
                if !carry {
                    break;
                }
                idx[i] += 1;
                if idx[i] < per_column[i].len() {
                    carry = false;
                } else {
                    idx[i] = 0;
                }
            }
            if carry {
                break;
            }
        }
        Ok(Some(out))
    }

    // -- INSERT ------------------------------------------------------------

    fn insert(&self, s: &InsertStatement) -> Result<WriteOutcome> {
        let table = self.resolve_table(&s.table)?;
        let ts = self.statement_timestamp(&s.timestamp)?;
        let ttl = self.statement_ttl(&s.ttl, table)?;
        let mut values = BTreeMap::new();
        let mut nulls = BTreeSet::new();
        if let Some(json) = &s.json {
            let text = match self.eval(json, &CqlType::Text)? {
                Some(CqlValue::Text(text)) => text,
                Some(CqlValue::Ascii(text)) => text,
                _ => {
                    return Err(CassandraError::Invalid(
                        "INSERT JSON expects a JSON object literal".into(),
                    ))
                }
            };
            values = json_to_value(table, &text)?;
            if !s.columns.is_empty() {
                return Err(CassandraError::Invalid(
                    "Cannot mix INSERT JSON with an explicit column list".into(),
                ));
            }
        } else {
            if s.columns.len() != s.values.len() {
                return Err(CassandraError::Invalid(
                    "Unmatched column names/values".into(),
                ));
            }
            let mut seen = BTreeSet::new();
            for (name, expr) in s.columns.iter().zip(&s.values) {
                if !seen.insert(name.clone()) {
                    return Err(CassandraError::Invalid(format!(
                        "Multiple definitions for column {name}"
                    )));
                }
                let column = table.column(name).ok_or_else(|| {
                    CassandraError::Schema(crate::schema::SchemaError::ColumnNotFound(name.clone()))
                })?;
                match self.eval(expr, &column.ty)? {
                    Some(value) => {
                        values.insert(name.clone(), value);
                    }
                    None => {
                        if column.is_primary_key() {
                            return Err(CassandraError::Invalid(format!(
                                "Invalid null value for primary key column {name}"
                            )));
                        }
                        if column.ty.is_counter() {
                            return Err(CassandraError::Invalid(format!(
                                "Cannot insert a null value into counter column {name}"
                            )));
                        }
                        nulls.insert(name.clone());
                    }
                }
            }
        }
        self.build_insert(table, values, &nulls, ts, ttl, s.if_not_exists)
    }

    fn build_insert(
        &self,
        table: &Table,
        values: BTreeMap<String, CqlValue>,
        nulls: &BTreeSet<String>,
        ts: i64,
        ttl: Option<i64>,
        if_not_exists: bool,
    ) -> Result<WriteOutcome> {
        if table.has_counter() {
            return Err(CassandraError::Invalid(
                "INSERT statements are not allowed on counter tables, use UPDATE instead".into(),
            ));
        }
        for name in table.primary_key_names() {
            if !values.contains_key(&name) {
                let what = if table.partition_key.contains(&name) {
                    "partition key"
                } else {
                    "clustering key"
                };
                return Err(CassandraError::Invalid(format!(
                    "Some {what} parts are missing: {name}"
                )));
            }
        }
        for name in values.keys().chain(nulls.iter()) {
            if table.column(name).is_none() {
                return Err(CassandraError::Schema(
                    crate::schema::SchemaError::ColumnNotFound(name.clone()),
                ));
            }
        }
        let partition = keys::encode_partition_key(table, &values);
        let clustering = keys::encode_clustering(table, &values);
        if if_not_exists && !self.access.commit_lwt_enabled() {
            let existing = self.rows_for(table, &values)?;
            if let Some(row) = existing.iter().find(|r| r.clustering == clustering) {
                return Ok(WriteOutcome {
                    mutations: Vec::new(),
                    result: self.conditional_result(table, false, Some(row)),
                    expected: None,
                    lwt_compare: None,
                });
            }
        }
        let mut mutation = Mutation::new(&table.keyspace, &table.name, partition, ts);
        for col in &table.columns {
            if let Some(value) = values.get(&col.name) {
                self.push_value(&mut mutation, col, &clustering, Vec::new(), value, ts, ttl)?;
            } else if nulls.contains(&col.name) {
                self.push_tombstone(&mut mutation, col, &clustering, Vec::new())?;
            }
        }
        if !insert_replaces_whole_row(table, &values, nulls) {
            mutation.cell_overlay = true;
        }
        let result = if if_not_exists && !self.access.commit_lwt_enabled() {
            self.conditional_result(table, true, None)
        } else {
            ExecResult::Void
        };
        let mut outcome = WriteOutcome::one(mutation, result);
        if if_not_exists {
            outcome.expected = Some(spacestorage_types::ExpectedVersion::Absent);
        }
        Ok(outcome)
    }

    // -- UPDATE ------------------------------------------------------------

    fn update(&self, s: &UpdateStatement) -> Result<WriteOutcome> {
        let table = self.resolve_table(&s.table)?;
        let ts = self.statement_timestamp(&s.timestamp)?;
        let ttl = self.statement_ttl(&s.ttl, table)?;
        let pk = self.write_key(table, &s.where_clause)?;
        let partition = keys::encode_partition_key(table, &pk);
        let clustering = keys::encode_clustering(table, &pk);
        let rows = self.rows_for(table, &pk)?;
        let current = rows.iter().find(|r| r.clustering == clustering);
        let conditional = s.if_exists || !s.conditions.is_empty();
        if s.if_exists && current.is_none() {
            return Ok(WriteOutcome {
                mutations: Vec::new(),
                result: self.conditional_result(table, false, None),
                expected: None,
                lwt_compare: None,
            });
        }
        if !self.access.commit_lwt_enabled()
            && !s.conditions.is_empty()
            && !self.conditions_hold(table, current, &s.conditions)?
        {
            return Ok(WriteOutcome {
                mutations: Vec::new(),
                result: self.conditional_result(table, false, current),
                expected: None,
                lwt_compare: None,
            });
        }
        let mut mutation = Mutation::new(&table.keyspace, &table.name, partition, ts);
        mutation.cell_overlay = true;
        for assignment in &s.assignments {
            self.collection_assignment(table, &clustering, current, &mut mutation, assignment, ts, ttl)?;
        }
        if mutation.ops.is_empty() {
            return Ok(WriteOutcome::void());
        }
        if self.access.commit_lwt_enabled()
            && conditional
            && !self.conditions_hold(table, current, &s.conditions)?
        {
            return Ok(WriteOutcome {
                mutations: Vec::new(),
                result: self.conditional_result(table, false, current),
                expected: None,
                lwt_compare: None,
            });
        }
        let result = if conditional && !self.access.commit_lwt_enabled() {
            self.conditional_result(table, true, None)
        } else {
            ExecResult::Void
        };
        let mut outcome = WriteOutcome::one(mutation, result);
        if self.access.commit_lwt_enabled() && conditional {
            outcome.lwt_compare = Some(if s.conditions.is_empty() {
                LwtCompare::AnyPresent
            } else {
                LwtCompare::ExactFromRead
            });
        }
        Ok(outcome)
    }

    fn collection_assignment(
        &self,
        table: &Table,
        clustering: &[u8],
        current: Option<&Row>,
        mutation: &mut Mutation,
        assignment: &Assignment,
        ts: i64,
        ttl: Option<i64>,
    ) -> Result<()> {
        match assignment {
            Assignment::Add { .. } | Assignment::Sub { .. } => {
                self.counter_assignment(table, clustering, current, mutation, assignment, ts)
            }
            Assignment::ListAppend { .. }
            | Assignment::ListPrepend { .. }
            | Assignment::ListRemove { .. } => {
                self.list_assignment(table, clustering, current, mutation, assignment, ts, ttl)
            }
            Assignment::Set {
                column,
                value,
                path,
            } => {
                let col = table.column(column).ok_or_else(|| {
                    CassandraError::Schema(crate::schema::SchemaError::ColumnNotFound(
                        column.clone(),
                    ))
                })?;
                if col.is_primary_key() {
                    return Err(CassandraError::Invalid(format!(
                        "PRIMARY KEY part {column} found in SET part"
                    )));
                }
                if col.ty.is_counter() {
                    return Err(CassandraError::Invalid(format!(
                        "Cannot set the value of counter column {column} (except by using counter update)"
                    )));
                }
                if path.is_empty() {
                    match self.eval(value, &col.ty)? {
                        Some(v) => {
                            self.push_value(mutation, col, clustering, Vec::new(), &v, ts, ttl)
                        }
                        None => self.push_tombstone(mutation, col, clustering, Vec::new()),
                    }
                } else {
                    self.assign_element(table, clustering, current, mutation, col, path, value, ts, ttl)
                }
            }
        }
    }

    fn counter_assignment(
        &self,
        table: &Table,
        clustering: &[u8],
        current: Option<&Row>,
        mutation: &mut Mutation,
        assignment: &Assignment,
        ts: i64,
    ) -> Result<()> {
        let (column, value, sign) = match assignment {
            Assignment::Add { column, value } => (column, value, 1i64),
            Assignment::Sub { column, value } => (column, value, -1i64),
            _ => unreachable!("counter_assignment only handles Add/Sub"),
        };
        let col = table.column(column).ok_or_else(|| {
            CassandraError::Schema(crate::schema::SchemaError::ColumnNotFound(column.clone()))
        })?;
        if !col.ty.is_counter() {
            return Err(CassandraError::Invalid(format!(
                "Column {column} is not of type counter"
            )));
        }
        let delta = match self.eval(value, &col.ty)? {
            Some(CqlValue::Counter(v)) | Some(CqlValue::Bigint(v)) => v,
            Some(CqlValue::Int(v)) => v as i64,
            Some(CqlValue::Smallint(v)) => v as i64,
            Some(CqlValue::Tinyint(v)) => v as i64,
            _ => {
                return Err(CassandraError::Invalid(
                    "Counter update requires an integer delta".into(),
                ))
            }
        };
        let previous = current
            .and_then(|row| row.values.get(column))
            .and_then(|value| match value {
                CqlValue::Counter(v) | CqlValue::Bigint(v) => Some(*v),
                _ => None,
            })
            .unwrap_or(0);
        let next = if sign > 0 {
            previous.saturating_add(delta)
        } else {
            previous.saturating_sub(delta)
        };
        let value = CqlValue::Counter(next);
        let bytes = encode_value(&col.ty, &value)?;
        let (key, is_static, expires) = cell_target(col, clustering, Vec::new(), None);
        mutation.push(key, Cell::value(bytes, ts, expires), is_static);
        Ok(())
    }

    fn list_assignment(
        &self,
        table: &Table,
        clustering: &[u8],
        current: Option<&Row>,
        mutation: &mut Mutation,
        assignment: &Assignment,
        ts: i64,
        ttl: Option<i64>,
    ) -> Result<()> {
        let (column, value, append, prepend, remove) = match assignment {
            Assignment::ListAppend { column, value } => (column, value, true, false, false),
            Assignment::ListPrepend { column, value } => (column, value, false, true, false),
            Assignment::ListRemove { column, value } => (column, value, false, false, true),
            _ => unreachable!("list_assignment only handles list forms"),
        };
        let col = table.column(column).ok_or_else(|| {
            CassandraError::Schema(crate::schema::SchemaError::ColumnNotFound(column.clone()))
        })?;
        if col.is_primary_key() {
            return Err(CassandraError::Invalid(format!(
                "PRIMARY KEY part {column} found in SET part"
            )));
        }
        let existing = current.and_then(|row| row.values.get(column)).cloned();
        let delta = self.eval(value, &col.ty)?;
        let updated = match col.ty.unfrozen() {
            CqlType::List(_) => {
                let mut list = match existing {
                    Some(CqlValue::List(items)) => items,
                    None => Vec::new(),
                    _ => Vec::new(),
                };
                let Some(CqlValue::List(items)) = delta else {
                    return Err(CassandraError::Invalid(
                        "List update requires a list literal".into(),
                    ));
                };
                if append {
                    list.extend(items);
                } else if prepend {
                    let mut combined = items;
                    combined.extend(list);
                    list = combined;
                } else if remove {
                    list.retain(|item| !items.iter().any(|x| x.cmp_total(item) == Ordering::Equal));
                }
                CqlValue::List(list)
            }
            CqlType::Set(_) => {
                let mut set = match existing {
                    Some(CqlValue::Set(items)) => items,
                    None => Vec::new(),
                    _ => Vec::new(),
                };
                let Some(CqlValue::Set(items)) = delta else {
                    return Err(CassandraError::Invalid(
                        "Set update requires a set literal".into(),
                    ));
                };
                for item in items {
                    if remove {
                        set.retain(|existing| existing.cmp_total(&item) != Ordering::Equal);
                    } else if !set.iter().any(|existing| existing.cmp_total(&item) == Ordering::Equal) {
                        set.push(item);
                    }
                }
                set.sort_by(|a, b| a.cmp_total(b));
                CqlValue::Set(set)
            }
            CqlType::Map(_, _) => {
                let mut map = match existing {
                    Some(CqlValue::Map(entries)) => entries,
                    None => Vec::new(),
                    _ => Vec::new(),
                };
                let Some(CqlValue::Map(entries)) = delta else {
                    return Err(CassandraError::Invalid(
                        "Map update requires a map literal".into(),
                    ));
                };
                for (key, value) in entries {
                    if remove {
                        map.retain(|(existing, _)| existing.cmp_total(&key) != Ordering::Equal);
                    } else {
                        map.retain(|(existing, _)| existing.cmp_total(&key) != Ordering::Equal);
                        map.push((key, value));
                    }
                }
                map.sort_by(|a, b| a.0.cmp_total(&b.0));
                CqlValue::Map(map)
            }
            _ => {
                return Err(CassandraError::Unsupported(format!(
                    "Collection assignment is not supported on column {column} of type {}",
                    col.ty.cql_name()
                )))
            }
        };
        self.push_value(mutation, col, clustering, Vec::new(), &updated, ts, ttl)
    }

    #[allow(clippy::too_many_arguments)]
    fn assign_element(
        &self,
        table: &Table,
        clustering: &[u8],
        current: Option<&Row>,
        mutation: &mut Mutation,
        col: &Column,
        path: &[Expr],
        value: &Expr,
        ts: i64,
        ttl: Option<i64>,
    ) -> Result<()> {
        if col.ty.is_frozen() {
            return Err(CassandraError::Invalid(format!(
                "Cannot assign to an element of frozen column {}",
                col.name
            )));
        }
        let _ = table;
        match col.ty.unfrozen() {
            CqlType::Map(key_ty, value_ty) => {
                if path.len() != 1 {
                    return Err(CassandraError::Unsupported(
                        "Map assignment expects exactly one key".into(),
                    ));
                }
                let key = self.eval_required(&path[0], key_ty, &col.name)?;
                let element_ty =
                    CqlType::Tuple(vec![(**key_ty).clone(), (**value_ty).clone()]);
                match self.eval(value, value_ty)? {
                    Some(value) => {
                        let element =
                            CqlValue::Tuple(vec![Some(key), Some(value)]);
                        let encoded = encode_value(&element_ty, &element)?;
                        let (key_cell, is_static, expires) =
                            cell_target(col, clustering, keys::encode_path(&encoded), ttl);
                        mutation.push(key_cell, Cell::value(encoded, ts, expires), is_static);
                    }
                    None => {
                        let key_cell = CqlValue::Tuple(vec![Some(key), None]);
                        let encoded = encode_value(&element_ty, &key_cell)?;
                        let (key_cell, is_static, _) =
                            cell_target(col, clustering, keys::encode_path(&encoded), None);
                        mutation.push(key_cell, Cell::tombstone(ts, self.now), is_static);
                    }
                }
                Ok(())
            }
            CqlType::List(element_ty) => {
                if path.len() != 1 {
                    return Err(CassandraError::Unsupported(
                        "List assignment expects exactly one index".into(),
                    ));
                }
                let index = match self.eval(&path[0], &CqlType::Int)? {
                    Some(CqlValue::Int(i)) if i >= 0 => i as usize,
                    _ => {
                        return Err(CassandraError::Invalid(
                            "List index must be a non-negative integer".into(),
                        ))
                    }
                };
                let mut list = match current.and_then(|row| row.values.get(&col.name)) {
                    Some(CqlValue::List(items)) => items.clone(),
                    _ => Vec::new(),
                };
                if index >= list.len() {
                    return Err(CassandraError::Invalid(format!(
                        "List index {index} is out of bounds (size {})",
                        list.len()
                    )));
                }
                match self.eval(value, element_ty)? {
                    Some(v) => list[index] = v,
                    None => {
                        list.remove(index);
                    }
                }
                self.push_value(mutation, col, clustering, Vec::new(), &CqlValue::List(list), ts, ttl)
            }
            CqlType::Udt { fields, .. } => {
                if path.len() != 1 {
                    return Err(CassandraError::Unsupported(
                        "User-defined type assignment expects exactly one field".into(),
                    ));
                }
                let field = match &path[0] {
                    Expr::Bare(name) | Expr::Column(name) => name.clone(),
                    _ => {
                        return Err(CassandraError::Invalid(
                            "User-defined type field must be an identifier".into(),
                        ))
                    }
                };
                let (position, field_ty) = fields
                    .iter()
                    .enumerate()
                    .find(|(_, (name, _))| name.eq_ignore_ascii_case(&field))
                    .map(|(i, (_, ty))| (i, ty.clone()))
                    .ok_or_else(|| {
                        CassandraError::Invalid(format!(
                            "Unknown field {field} in user-defined type {}",
                            col.ty.cql_name()
                        ))
                    })?;
                let mut values = match current.and_then(|row| row.values.get(&col.name)) {
                    Some(CqlValue::Udt(values)) => values.clone(),
                    _ => fields
                        .iter()
                        .map(|(name, _)| (name.clone(), None))
                        .collect::<Vec<_>>(),
                };
                if values.len() != fields.len() {
                    values = fields
                        .iter()
                        .map(|(name, _)| (name.clone(), None))
                        .collect();
                }
                values[position].1 = self.eval(value, &field_ty)?;
                self.push_value(mutation, col, clustering, Vec::new(), &CqlValue::Udt(values), ts, ttl)
            }
            _ => Err(CassandraError::Unsupported(format!(
                "Subscript assignment is not supported on column {} of type {}",
                col.name,
                col.ty.cql_name()
            ))),
        }
    }

    // -- DELETE ------------------------------------------------------------

    fn delete(&self, s: &DeleteStatement) -> Result<WriteOutcome> {
        let table = self.resolve_table(&s.table)?;
        let ts = self.statement_timestamp(&s.timestamp)?;
        let keys = self.key_restrictions(table, &s.where_clause)?;
        for (column, _, _) in &keys.range {
            if !table.clustering_key.contains(column) {
                return Err(CassandraError::Invalid(format!(
                    "Non PRIMARY KEY columns found in where clause: {column}"
                )));
            }
        }
        for column in keys.in_values.keys() {
            if !table.primary_key_names().contains(column) {
                return Err(CassandraError::Invalid(format!(
                    "Non PRIMARY KEY columns found in where clause: {column}"
                )));
            }
        }
        for column in keys.contains.iter().map(|(c, _, _)| c) {
            return Err(CassandraError::Invalid(format!(
                "CONTAINS restrictions are not supported in a DELETE where clause: {column}"
            )));
        }
        for column in &s.columns {
            let col = table.column(column).ok_or_else(|| {
                CassandraError::Schema(crate::schema::SchemaError::ColumnNotFound(column.clone()))
            })?;
            if col.is_primary_key() {
                return Err(CassandraError::Invalid(format!(
                    "Invalid identifier {column} for deletion (should not be a PRIMARY KEY part)"
                )));
            }
        }
        let partitions = self.address_partitions(table, &keys)?;
        let full_pk = table
            .clustering_key
            .iter()
            .all(|name| keys.eq.contains_key(name))
            && keys.in_values.is_empty()
            && keys.range.is_empty();
        let conditional = s.if_exists || !s.conditions.is_empty();
        if conditional && !full_pk {
            return Err(CassandraError::Unsupported(
                "Conditional DELETE requires the full primary key".into(),
            ));
        }
        let mut mutations = Vec::new();
        let result;
        let mut failure: Option<ExecResult> = None;
        for pk in partitions {
            let partition = keys::encode_partition_key(table, &pk);
            let rows = self.rows_for(table, &pk)?;
            let matching: Vec<&Row> = rows
                .iter()
                .filter(|row| self.row_matches_clustering(table, row, &keys))
                .collect();
            if conditional {
                let target = matching.first().copied();
                let holds = if s.if_exists {
                    target.is_some()
                } else {
                    self.conditions_hold(table, target, &s.conditions)?
                };
                if !holds {
                    failure = Some(self.conditional_result(table, false, target));
                    break;
                }
            }
            let mut mutation = Mutation::new(&table.keyspace, &table.name, partition, ts);
            mutation.cell_overlay = true;
            if s.columns.is_empty() {
                if !has_clustering_restriction(table, &keys) {
                    mutation.partition_tombstone = Some(Cell::tombstone(ts, self.now));
                } else if let Some(combinations) = self.clustering_combinations(table, &keys)? {
                    for clustering in combinations {
                        mutation.push(
                            CellKey {
                                clustering,
                                column: String::new(),
                                path: Vec::new(),
                            },
                            Cell::tombstone(ts, self.now),
                            false,
                        );
                    }
                } else {
                    for row in &matching {
                        mutation.push(
                            CellKey {
                                clustering: row.clustering.clone(),
                                column: String::new(),
                                path: Vec::new(),
                            },
                            Cell::tombstone(ts, self.now),
                            false,
                        );
                    }
                }
            } else {
                for name in &s.columns {
                    let col = table.column(name).expect("validated column");
                    if col.kind == ColumnKind::Static {
                        mutation.push(
                            CellKey {
                                clustering: Vec::new(),
                                column: col.name.clone(),
                                path: Vec::new(),
                            },
                            Cell::tombstone(ts, self.now),
                            true,
                        );
                        continue;
                    }
                    if let Some(combinations) = self.clustering_combinations(table, &keys)? {
                        for clustering in combinations {
                            mutation.push(
                                CellKey {
                                    clustering,
                                    column: col.name.clone(),
                                    path: Vec::new(),
                                },
                                Cell::tombstone(ts, self.now),
                                false,
                            );
                        }
                    } else {
                        for row in &matching {
                            mutation.push(
                                CellKey {
                                    clustering: row.clustering.clone(),
                                    column: col.name.clone(),
                                    path: Vec::new(),
                                },
                                Cell::tombstone(ts, self.now),
                                false,
                            );
                        }
                    }
                }
            }
            if !mutation.ops.is_empty() || mutation.partition_tombstone.is_some() {
                mutations.push(mutation);
            }
        }
        if let Some(result) = failure {
            return Ok(WriteOutcome {
                mutations: Vec::new(),
                result,
                expected: None,
                lwt_compare: None,
            });
        }
        result = if conditional && !self.access.commit_lwt_enabled() {
            self.conditional_result(table, true, None)
        } else {
            ExecResult::Void
        };
        let mut outcome = WriteOutcome {
            mutations,
            result,
            expected: None,
            lwt_compare: None,
        };
        if self.access.commit_lwt_enabled() && conditional && !outcome.mutations.is_empty() {
            outcome.lwt_compare = Some(if s.conditions.is_empty() {
                LwtCompare::AnyPresent
            } else {
                LwtCompare::ExactFromRead
            });
        }
        Ok(outcome)
    }

    // -- BATCH -------------------------------------------------------------

    fn batch(&self, batch: &Batch) -> Result<WriteOutcome> {
        let mut mutations = Vec::new();
        let mut counters = 0usize;
        for statement in &batch.statements {
            let mut outcome = match statement {
                BatchStatement::Insert(s) => {
                    if s.if_not_exists {
                        return Err(CassandraError::Unsupported(
                            "Conditional statements are not supported inside a BATCH".into(),
                        ));
                    }
                    let mut s = s.clone();
                    if s.timestamp.is_none() {
                        s.timestamp = batch.timestamp.clone();
                    }
                    self.insert(&s)?
                }
                BatchStatement::Update(s) => {
                    if s.if_exists || !s.conditions.is_empty() {
                        return Err(CassandraError::Unsupported(
                            "Conditional statements are not supported inside a BATCH".into(),
                        ));
                    }
                    let table = self.resolve_table(&s.table)?;
                    if table.has_counter() {
                        counters += 1;
                    }
                    let mut s = s.clone();
                    if s.timestamp.is_none() {
                        s.timestamp = batch.timestamp.clone();
                    }
                    self.update(&s)?
                }
                BatchStatement::Delete(s) => {
                    if s.if_exists || !s.conditions.is_empty() {
                        return Err(CassandraError::Unsupported(
                            "Conditional statements are not supported inside a BATCH".into(),
                        ));
                    }
                    let mut s = s.clone();
                    if s.timestamp.is_none() {
                        s.timestamp = batch.timestamp.clone();
                    }
                    self.delete(&s)?
                }
            };
            mutations.append(&mut outcome.mutations);
        }
        match batch.kind {
            BatchKind::Counter if counters != batch.statements.len() => {
                return Err(CassandraError::Invalid(
                    "Cannot mix counter and non counter statements in a counter batch".into(),
                ))
            }
            BatchKind::Logged | BatchKind::Unlogged if counters > 0 => {
                return Err(CassandraError::Invalid(
                    "Cannot include a counter statement in a non-counter batch".into(),
                ))
            }
            _ => {}
        }
        Ok(WriteOutcome {
            mutations,
            result: ExecResult::Void,
            expected: None,
            lwt_compare: None,
        })
    }
}

/// `[applied]` row for LWT on the commit compare path (`030` T106).
pub(crate) fn lwt_applied_result(
    _table: &Table,
    applied: bool,
    committed: Option<&spacestorage_commit::Committed>,
) -> ExecResult {
    let mut columns = vec![
        ColumnSpec::new("", "", "[applied]", CqlType::Boolean),
        ColumnSpec::new("", "", "[crash_durable]", CqlType::Boolean),
        ColumnSpec::new("", "", "[interim]", CqlType::Text),
    ];
    let mut set = RowSet::empty(columns);
    let crash = committed.is_some_and(|c| c.crash_durable);
    let interim = committed
        .map(|c| spacestorage_commit::interim_label(c.interim))
        .unwrap_or("none");
    set.rows.push(vec![
        Some(vec![u8::from(applied)]),
        Some(vec![u8::from(crash)]),
        Some(interim.as_bytes().to_vec()),
    ]);
    ExecResult::Rows(set)
}

/// Whether the `WHERE` clause restricts at least one clustering column.
/// `true` when every non-PK column is present as a value or explicit null.
fn insert_replaces_whole_row(
    table: &Table,
    values: &BTreeMap<String, CqlValue>,
    nulls: &BTreeSet<String>,
) -> bool {
    table.columns.iter().all(|col| {
        col.is_primary_key() || values.contains_key(&col.name) || nulls.contains(&col.name)
    })
}

fn has_clustering_restriction(table: &Table, keys: &KeyRestrictions) -> bool {
    table.clustering_key.iter().any(|name| {
        keys.eq.contains_key(name)
            || keys.in_values.contains_key(name)
            || keys.range.iter().any(|(column, _, _)| column == name)
    })
}

/// Where one cell lives: static cells are partition-scoped and PK columns never
/// expire.
fn cell_target(
    col: &Column,
    clustering: &[u8],
    path: Vec<u8>,
    ttl: Option<i64>,
) -> (CellKey, bool, Option<i64>) {
    let is_static = matches!(col.kind, ColumnKind::PartitionKey | ColumnKind::Static);
    let key = CellKey {
        clustering: if is_static {
            Vec::new()
        } else {
            clustering.to_vec()
        },
        column: col.name.clone(),
        path,
    };
    let expires = if is_static || col.is_primary_key() {
        None
    } else {
        ttl
    };
    (key, is_static, expires)
}

fn compare_holds(ordering: Ordering, op: CompareOp) -> bool {
    match op {
        CompareOp::Eq => ordering == Ordering::Equal,
        CompareOp::Ne => ordering != Ordering::Equal,
        CompareOp::Lt => ordering == Ordering::Less,
        CompareOp::Lte => ordering != Ordering::Greater,
        CompareOp::Gt => ordering == Ordering::Greater,
        CompareOp::Gte => ordering != Ordering::Less,
        CompareOp::In | CompareOp::Contains | CompareOp::ContainsKey | CompareOp::Like => false,
    }
}

// ---------------------------------------------------------------------------
// INSERT JSON
// ---------------------------------------------------------------------------

/// Convert a JSON object into column values for `INSERT ... JSON`.
pub(super) fn json_to_value(
    table: &Table,
    text: &str,
) -> Result<BTreeMap<String, CqlValue>> {
    let value: serde_json::Value = serde_json::from_str(text)
        .map_err(|e| CassandraError::Invalid(format!("Invalid JSON: {e}")))?;
    let serde_json::Value::Object(object) = value else {
        return Err(CassandraError::Invalid(
            "INSERT JSON expects a JSON object".into(),
        ));
    };
    let mut out = BTreeMap::new();
    for (name, json) in object {
        let column = table.column(&name).ok_or_else(|| {
            CassandraError::Schema(crate::schema::SchemaError::ColumnNotFound(name.clone()))
        })?;
        if let Some(value) = json_to_cql(&column.ty, &json)? {
            out.insert(name, value);
        } else if column.is_primary_key() {
            return Err(CassandraError::Invalid(format!(
                "Invalid null value for primary key column {name}"
            )));
        }
    }
    Ok(out)
}

fn json_to_cql(ty: &CqlType, json: &serde_json::Value) -> Result<Option<CqlValue>> {
    match json {
        serde_json::Value::Null => Ok(None),
        serde_json::Value::Bool(b) => Ok(Some(CqlValue::Boolean(*b))),
        serde_json::Value::Number(n) => {
            if ty.unfrozen() == &CqlType::Double || ty.unfrozen() == &CqlType::Float {
                let v = n
                    .as_f64()
                    .ok_or_else(|| CassandraError::Invalid("Invalid number".into()))?;
                if ty.unfrozen() == &CqlType::Float {
                    return Ok(Some(CqlValue::Float(v as f32)));
                }
                return Ok(Some(CqlValue::Double(v)));
            }
            parse_json_literal(ty, &n.to_string()).map(Some)
        }
        serde_json::Value::String(s) => {
            if matches!(ty.unfrozen(), CqlType::Blob) {
                let hex = s.strip_prefix("0x").or_else(|| s.strip_prefix("0X"));
                if let Some(hex) = hex {
                    let bytes = decode_hex(hex)
                        .ok_or_else(|| CassandraError::Invalid("Invalid blob in JSON".into()))?;
                    return Ok(Some(CqlValue::Blob(bytes)));
                }
            }
            match ty.unfrozen() {
                CqlType::Text => Ok(Some(CqlValue::Text(s.clone()))),
                CqlType::Ascii => Ok(Some(CqlValue::Ascii(s.clone()))),
                _ => parse_json_literal(ty, s).map(Some),
            }
        }
        serde_json::Value::Array(items) => match ty.unfrozen() {
            CqlType::List(element) => {
                let mut out = Vec::with_capacity(items.len());
                for item in items {
                    out.push(
                        json_to_cql(element, item)?.ok_or_else(|| {
                            CassandraError::Invalid("null element in a list".into())
                        })?,
                    );
                }
                Ok(Some(CqlValue::List(out)))
            }
            CqlType::Set(element) => {
                let mut out = Vec::with_capacity(items.len());
                for item in items {
                    out.push(
                        json_to_cql(element, item)?.ok_or_else(|| {
                            CassandraError::Invalid("null element in a set".into())
                        })?,
                    );
                }
                Ok(Some(CqlValue::Set(out)))
            }
            CqlType::Tuple(types) => {
                if types.len() != items.len() {
                    return Err(CassandraError::Invalid(format!(
                        "Tuple expects {} elements, got {}",
                        types.len(),
                        items.len()
                    )));
                }
                let mut out = Vec::with_capacity(items.len());
                for (ty, item) in types.iter().zip(items) {
                    out.push(json_to_cql(ty, item)?);
                }
                Ok(Some(CqlValue::Tuple(out)))
            }
            other => Err(CassandraError::Invalid(format!(
                "Cannot store a JSON array in column of type {}",
                other.cql_name()
            ))),
        },
        serde_json::Value::Object(fields) => match ty.unfrozen() {
            CqlType::Map(key_ty, value_ty) => {
                let mut out = Vec::with_capacity(fields.len());
                for (key, value) in fields {
                    let key = parse_json_literal(key_ty, key)?;
                    let value = json_to_cql(value_ty, value)?.ok_or_else(|| {
                        CassandraError::Invalid("null value in a map".into())
                    })?;
                    out.push((key, value));
                }
                Ok(Some(CqlValue::Map(out)))
            }
            CqlType::Udt {
                fields: udt_fields, ..
            } => {
                let mut out = Vec::with_capacity(udt_fields.len());
                for (name, field_ty) in udt_fields {
                    let value = match fields.get(name) {
                        Some(json) => json_to_cql(field_ty, json)?,
                        None => None,
                    };
                    out.push((name.clone(), value));
                }
                Ok(Some(CqlValue::Udt(out)))
            }
            other => Err(CassandraError::Invalid(format!(
                "Cannot store a JSON object in column of type {}",
                other.cql_name()
            ))),
        },
    }
}

fn parse_json_literal(ty: &CqlType, text: &str) -> Result<CqlValue> {
    match ty.unfrozen() {
        CqlType::Text => Ok(CqlValue::Text(text.to_string())),
        CqlType::Ascii => Ok(CqlValue::Ascii(text.to_string())),
        _ => CqlValue::parse_literal(ty, text).map_err(|e| {
            CassandraError::Invalid(format!("Invalid value for {}: {e}", ty.cql_name()))
        }),
    }
}

fn decode_hex(text: &str) -> Option<Vec<u8>> {
    if text.len() % 2 != 0 {
        return None;
    }
    let mut out = Vec::with_capacity(text.len() / 2);
    let bytes = text.as_bytes();
    let mut i = 0;
    while i < bytes.len() {
        let high = hex_digit(bytes[i])?;
        let low = hex_digit(bytes[i + 1])?;
        out.push((high << 4) | low);
        i += 2;
    }
    Some(out)
}

fn hex_digit(byte: u8) -> Option<u8> {
    match byte {
        b'0'..=b'9' => Some(byte - b'0'),
        b'a'..=b'f' => Some(byte - b'a' + 10),
        b'A'..=b'F' => Some(byte - b'A' + 10),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn compare_holds_matches_cql_operators() {
        assert!(compare_holds(Ordering::Equal, CompareOp::Eq));
        assert!(!compare_holds(Ordering::Less, CompareOp::Gte));
        assert!(compare_holds(Ordering::Less, CompareOp::Lte));
        assert!(compare_holds(Ordering::Greater, CompareOp::Ne));
    }

    #[test]
    fn json_blob_uses_hex() {
        let json: serde_json::Value = serde_json::json!("0xC0FFEE");
        let value = json_to_cql(&CqlType::Blob, &json).unwrap().unwrap();
        assert_eq!(value, CqlValue::Blob(vec![0xC0, 0xFF, 0xEE]));
    }

    #[test]
    fn json_list_and_map_convert() {
        let list = serde_json::json!([1, 2, 3]);
        let value = json_to_cql(&CqlType::List(Box::new(CqlType::Int)), &list)
            .unwrap()
            .unwrap();
        assert_eq!(
            value,
            CqlValue::List(vec![CqlValue::Int(1), CqlValue::Int(2), CqlValue::Int(3)])
        );

        let map = serde_json::json!({"a": 1});
        let value = json_to_cql(
            &CqlType::Map(Box::new(CqlType::Text), Box::new(CqlType::Int)),
            &map,
        )
        .unwrap()
        .unwrap();
        assert_eq!(
            value,
            CqlValue::Map(vec![(CqlValue::Text("a".into()), CqlValue::Int(1))])
        );
    }
}
