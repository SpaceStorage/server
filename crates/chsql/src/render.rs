//! `EXPLAIN AST` / `EXPLAIN SYNTAX` text (`T154`, `FR-CH-018`).
//!
//! Both renderers read the *parsed* statement, never the bound or lowered plan:
//! `AST` prints the statement tree, `SYNTAX` prints the statement back as SQL.
//! A statement the parser refused never reaches here, so the text always describes
//! a statement the engine accepted.

use crate::ast::*;

/// Render the parsed statement as an indented tree (`EXPLAIN AST`).
pub fn tree(statement: &Statement<StatementKind>) -> String {
    let mut out = String::new();
    write_statement(&statement.node, 0, &mut out);
    out
}

/// Render the parsed statement back as SQL (`EXPLAIN SYNTAX`).
pub fn sql(statement: &Statement<StatementKind>) -> String {
    statement_sql(&statement.node)
}

fn indent(level: usize, out: &mut String) {
    for _ in 0..level {
        out.push_str("  ");
    }
}

fn line(level: usize, text: impl AsRef<str>, out: &mut String) {
    indent(level, out);
    out.push_str(text.as_ref());
    out.push('\n');
}

fn write_statement(kind: &StatementKind, level: usize, out: &mut String) {
    match kind {
        StatementKind::CreateTable(create) => {
            line(level, format!("CreateTable {}", name_sql(&create.name)), out);
            for column in &create.columns {
                line(
                    level + 1,
                    format!("Column {} {}", ident_sql(&column.name), column.ty.as_str()),
                    out,
                );
                if let Some(default) = &column.default {
                    line(
                        level + 2,
                        format!("Default {}", literal_sql(default)),
                        out,
                    );
                }
            }
            line(
                level + 1,
                format!("Engine {}", create.engine.name),
                out,
            );
            if let Some(partition) = &create.partition_by {
                line(level + 1, format!("PartitionBy {}", partition_sql(partition)), out);
            }
            if !create.order_by.is_empty() {
                let keys: Vec<String> = create.order_by.iter().map(ident_sql).collect();
                line(level + 1, format!("OrderBy {}", keys.join(", ")), out);
            }
            if let Some(sample) = &create.sample_by {
                line(level + 1, format!("SampleBy {}", ident_sql(sample)), out);
            }
        }
        StatementKind::DropTable(drop) => {
            line(level, format!("DropTable {}", name_sql(&drop.name)), out);
        }
        StatementKind::TruncateTable(truncate) => {
            line(level, format!("TruncateTable {}", name_sql(&truncate.name)), out);
        }
        StatementKind::AlterTable(alter) => {
            line(level, format!("AlterTable {}", name_sql(&alter.name)), out);
            for command in &alter.commands {
                match command {
                    AlterCommand::Update {
                        assignments,
                        partition,
                        predicate,
                        ..
                    } => {
                        line(level + 1, "Update", out);
                        if let Some(partition) = partition {
                            line(
                                level + 2,
                                format!("InPartition {}", literal_sql(partition)),
                                out,
                            );
                        }
                        for assignment in assignments {
                            line(
                                level + 2,
                                format!(
                                    "Set {} = {}",
                                    ident_sql(&assignment.column),
                                    expr_sql(&assignment.expr)
                                ),
                                out,
                            );
                        }
                        if let Some(predicate) = predicate {
                            line(level + 2, format!("Where {}", expr_sql(predicate)), out);
                        }
                    }
                    AlterCommand::Delete {
                        partition,
                        predicate,
                        ..
                    } => {
                        line(level + 1, "Delete", out);
                        if let Some(partition) = partition {
                            line(
                                level + 2,
                                format!("InPartition {}", literal_sql(partition)),
                                out,
                            );
                        }
                        line(level + 2, format!("Where {}", expr_sql(predicate)), out);
                    }
                    AlterCommand::MaterializeTtl { .. } => {
                        line(level + 1, "MaterializeTtl", out);
                    }
                    AlterCommand::MovePartition {
                        partition,
                        destination,
                        ..
                    } => {
                        line(
                            level + 1,
                            format!(
                                "MovePartition {} To {}",
                                partition_selector_sql(partition),
                                destination_sql(destination)
                            ),
                            out,
                        );
                    }
                    AlterCommand::DetachPartition { partition, .. } => {
                        line(
                            level + 1,
                            format!("DetachPartition {}", partition_selector_sql(partition)),
                            out,
                        );
                    }
                    AlterCommand::DropPartition { partition, .. } => {
                        line(
                            level + 1,
                            format!("DropPartition {}", partition_selector_sql(partition)),
                            out,
                        );
                    }
                    AlterCommand::AttachPartition { partition, .. } => {
                        line(
                            level + 1,
                            format!("AttachPartition {}", partition_selector_sql(partition)),
                            out,
                        );
                    }
                    AlterCommand::ReplacePartition {
                        partition, source, ..
                    } => {
                        line(
                            level + 1,
                            format!(
                                "ReplacePartition {} From {}",
                                partition_selector_sql(partition),
                                name_sql(source)
                            ),
                            out,
                        );
                    }
                    AlterCommand::FetchPartition {
                        partition, source, ..
                    } => {
                        line(
                            level + 1,
                            format!(
                                "FetchPartition {} From {}",
                                partition_selector_sql(partition),
                                name_sql(source)
                            ),
                            out,
                        );
                    }
                    AlterCommand::Projection {
                        action,
                        name,
                        query,
                        ..
                    } => {
                        let verb = match action {
                            ProjectionAction::Add => "AddProjection",
                            ProjectionAction::Drop => "DropProjection",
                            ProjectionAction::Materialize => "MaterializeProjection",
                            ProjectionAction::Clear => "ClearProjection",
                        };
                        line(level + 1, format!("{verb} {}", ident_sql(name)), out);
                        if let Some(query) = query {
                            line(level + 2, format!("Query {}", select_sql(query)), out);
                        }
                    }
                    AlterCommand::ModifyColumn { column, ty, .. } => {
                        line(
                            level + 1,
                            format!(
                                "ModifyColumn {} {}",
                                ident_sql(column),
                                type_name_sql(ty)
                            ),
                            out,
                        );
                    }
                }
            }
        }
        StatementKind::Insert(insert) => {
            line(level, format!("Insert {}", name_sql(&insert.table)), out);
            if let Some(columns) = &insert.columns {
                let names: Vec<String> = columns.iter().map(ident_sql).collect();
                line(level + 1, format!("Columns {}", names.join(", ")), out);
            }
            match &insert.source {
                InsertSource::Values(rows) => {
                    line(level + 1, "Values", out);
                    for row in rows {
                        let cells: Vec<String> = row.iter().map(expr_sql).collect();
                        line(level + 2, cells.join(", "), out);
                    }
                }
                InsertSource::Select(select) => write_select(select, level + 1, out),
                InsertSource::Format { format } => {
                    line(level + 1, format!("Format {}", format.as_str()), out)
                }
            }
        }
        StatementKind::Select(select) => write_select(select, level, out),
        StatementKind::Explain { kind, statement } => {
            line(level, format!("Explain {:?}", kind).to_uppercase(), out);
            write_statement(&statement.node, level + 1, out);
        }
        StatementKind::DescribeTable { name, .. } => {
            line(level, format!("DescribeTable {}", name_sql(name)), out);
        }
        StatementKind::ShowTables { database, .. } => {
            let suffix = database
                .as_ref()
                .map(|db| format!(" FROM {}", ident_sql(db)))
                .unwrap_or_default();
            line(level, format!("ShowTables{suffix}"), out);
        }
        StatementKind::ShowCreateTable { name, .. } => {
            line(level, format!("ShowCreateTable {}", name_sql(name)), out);
        }
        StatementKind::ShowColumns { name, .. } => {
            line(level, format!("ShowColumns {}", name_sql(name)), out);
        }
        StatementKind::ShowDatabases { .. } => line(level, "ShowDatabases", out),
        StatementKind::ShowSettings { .. } => line(level, "ShowSettings", out),
        StatementKind::ShowProcesslist { .. } => line(level, "ShowProcesslist", out),
        StatementKind::ExistsTable { name, .. } => {
            line(level, format!("ExistsTable {}", name_sql(name)), out);
        }
        StatementKind::ExistsDatabase { database, .. } => {
            line(level, format!("ExistsDatabase {}", ident_sql(database)), out);
        }
        StatementKind::Set { settings, .. } => {
            line(level, "Set", out);
            for setting in settings {
                line(
                    level + 1,
                    format!(
                        "{} = {}",
                        ident_sql(&setting.name),
                        literal_sql(&setting.value)
                    ),
                    out,
                );
            }
        }
        StatementKind::RenameTable { pairs, .. } => {
            line(level, "RenameTable", out);
            for pair in pairs {
                line(
                    level + 1,
                    format!("{} To {}", name_sql(&pair.from), name_sql(&pair.to)),
                    out,
                );
            }
        }
        StatementKind::ExchangeTables { first, second, .. } => {
            line(
                level,
                format!("ExchangeTables {} And {}", name_sql(first), name_sql(second)),
                out,
            );
        }
        StatementKind::CreateView(create) => {
            line(level, "CreateView", out);
            line(level + 1, name_sql(&create.name), out);
            line(level + 1, view_security_sql(&create.security), out);
            write_select(&create.query, level + 1, out);
        }
        StatementKind::CreateMaterializedView(create) => {
            line(level, "CreateMaterializedView", out);
            line(level + 1, name_sql(&create.name), out);
            if let Some(seconds) = create.refresh_every_seconds {
                line(level + 1, format!("REFRESH EVERY {seconds} SECOND"), out);
            }
            line(level + 1, format!("TO {}", name_sql(&create.to)), out);
            write_select(&create.query, level + 1, out);
        }
        StatementKind::CreateDictionary(create) => {
            line(level, "CreateDictionary", out);
            line(level + 1, name_sql(&create.name), out);
            line(level + 1, format!("SOURCE {}", create.source.source), out);
            line(level + 1, format!("LAYOUT {}", create.layout.layout), out);
            line(
                level + 1,
                format!(
                    "LIFETIME MIN {} MAX {}",
                    create.lifetime.min_seconds, create.lifetime.max_seconds
                ),
                out,
            );
        }
        StatementKind::ReloadDictionary(reload) => {
            line(
                level,
                format!("ReloadDictionary {}", name_sql(&reload.name)),
                out,
            );
        }
        StatementKind::CreateIndex(create) => {
            line(level, format!("CreateIndex {}", ident_sql(&create.name)), out);
            line(level + 1, format!("ON {}", name_sql(&create.table)), out);
            line(level + 1, format!("Column {}", ident_sql(&create.column)), out);
            line(level + 1, format!("Type {}", create.index_type), out);
            line(level + 1, format!("Granularity {}", create.granularity), out);
        }
    }
}

fn view_security_sql(security: &ViewSecurity) -> String {
    match security {
        ViewSecurity::Invoker => "SQL SECURITY INVOKER".into(),
        ViewSecurity::Definer { principal } => {
            format!("DEFINER = {principal} SQL SECURITY DEFINER")
        }
    }
}

fn partition_selector_sql(partition: &PartitionSelector) -> String {
    match partition {
        PartitionSelector::Key(literal) => format!("PARTITION {}", literal_sql(literal)),
        PartitionSelector::Id(id) => format!("PARTITION ID '{}'", id.replace('\'', "''")),
    }
}

fn destination_sql(destination: &PartitionDestination) -> String {
    match destination {
        PartitionDestination::Table(name) => format!("TABLE {}", name_sql(name)),
        PartitionDestination::Disk(name) => format!("DISK '{}'", name.replace('\'', "''")),
        PartitionDestination::Volume(name) => format!("VOLUME '{}'", name.replace('\'', "''")),
    }
}

fn write_select(select: &Select, level: usize, out: &mut String) {
    if select.distinct {
        line(level, "SelectDistinct", out);
    } else {
        line(level, "Select", out);
    }
    line(level + 1, "Projection", out);
    for item in &select.projection {
        match item {
            SelectItem::Wildcard => line(level + 2, "*", out),
            SelectItem::WildcardExcept(names) => {
                let names: Vec<String> = names.iter().map(ident_sql).collect();
                line(level + 2, format!("* EXCEPT ({})", names.join(", ")), out);
            }
            SelectItem::WildcardReplace(replacements) => {
                line(level + 2, "* REPLACE", out);
                for (expr, name) in replacements {
                    line(
                        level + 3,
                        format!("{} AS {}", expr_sql(expr), ident_sql(name)),
                        out,
                    );
                }
            }
            SelectItem::Columns(matchers) => {
                let parts: Vec<String> = matchers
                    .iter()
                    .map(|matcher| match matcher {
                        ColumnMatcher::Regex(pattern) => format!("'{pattern}'"),
                        ColumnMatcher::Name(name) => ident_sql(name),
                    })
                    .collect();
                line(level + 2, format!("COLUMNS({})", parts.join(", ")), out);
            }
            SelectItem::Column { name, alias } => {
                let mut text = ident_sql(name);
                if let Some(alias) = alias {
                    text.push_str(" AS ");
                    text.push_str(&ident_sql(alias));
                }
                line(level + 2, text, out);
            }
            SelectItem::Expression { expr, alias } => {
                let mut text = expr_sql(expr);
                if let Some(alias) = alias {
                    text.push_str(" AS ");
                    text.push_str(&ident_sql(alias));
                }
                line(level + 2, text, out);
            }
        }
    }
    for cte in &select.ctes {
        line(level + 1, format!("With {}", ident_sql(&cte.name)), out);
        write_select(&cte.query, level + 2, out);
    }
    line(level + 1, format!("From {}", from_sql(&select.from)), out);
    for join in &select.joins {
        let mut text = format!("Join {} {}", join_kind_sql(join.kind), from_sql(&join.source));
        if let Some(on) = &join.on {
            text.push_str(&format!(" ON {}", expr_sql(on)));
        }
        line(level + 1, text, out);
    }
    if let Some(prewhere) = &select.prewhere {
        line(level + 1, format!("Prewhere {}", expr_sql(prewhere)), out);
    }
    if let Some(filter) = &select.filter {
        line(level + 1, format!("Where {}", expr_sql(filter)), out);
    }
    if !select.group_by.is_empty() || select.group_all {
        let keys: Vec<String> = select.group_by.iter().map(expr_sql).collect();
        let mut text = keys.join(", ");
        if select.group_all {
            text = "ALL".to_string();
        }
        match select.group_sets {
            GroupSet::None => {}
            GroupSet::Rollup => text.push_str(" WITH ROLLUP"),
            GroupSet::Cube => text.push_str(" WITH CUBE"),
        }
        line(level + 1, format!("GroupBy {text}"), out);
    }
    if let Some(having) = &select.having {
        line(level + 1, format!("Having {}", expr_sql(having)), out);
    }
    if !select.order_by.is_empty() {
        let keys: Vec<String> = select.order_by.iter().map(order_item_sql).collect();
        line(level + 1, format!("OrderBy {}", keys.join(", ")), out);
    }
    if let Some(limit) = select.limit {
        line(level + 1, format!("Limit {limit}"), out);
    }
    for arm in &select.set_ops {
        line(level + 1, format!("SetOp {:?}", arm.kind), out);
        write_select(&arm.select, level + 2, out);
    }
}

fn statement_sql(kind: &StatementKind) -> String {
    match kind {
        StatementKind::CreateTable(create) => create_sql(create),
        StatementKind::DropTable(drop) => {
            let mut text = String::from("DROP TABLE ");
            if drop.if_exists {
                text.push_str("IF EXISTS ");
            }
            text.push_str(&name_sql(&drop.name));
            if drop.sync {
                text.push_str(" SYNC");
            }
            text
        }
        StatementKind::Insert(insert) => insert_sql(insert),
        StatementKind::TruncateTable(truncate) => {
            let mut text = String::from("TRUNCATE TABLE ");
            if truncate.if_exists {
                text.push_str("IF EXISTS ");
            }
            text.push_str(&name_sql(&truncate.name));
            text
        }
        StatementKind::AlterTable(alter) => alter_sql(alter),
        StatementKind::Select(select) => select_sql(select),
        StatementKind::Explain { kind, statement } => {
            let keyword = match kind {
                ExplainKind::Ast => " AST",
                ExplainKind::Syntax => " SYNTAX",
                ExplainKind::Plan => " PLAN",
                ExplainKind::Pipeline => " PIPELINE",
                ExplainKind::Estimate => " ESTIMATE",
            };
            format!("EXPLAIN{keyword} {}", statement_sql(&statement.node))
        }
        StatementKind::DescribeTable { name, .. } => {
            format!("DESCRIBE TABLE {}", name_sql(name))
        }
        StatementKind::ShowTables { database, .. } => match database {
            Some(db) => format!("SHOW TABLES FROM {}", ident_sql(db)),
            None => "SHOW TABLES".into(),
        },
        StatementKind::ShowCreateTable { name, .. } => {
            format!("SHOW CREATE TABLE {}", name_sql(name))
        }
        StatementKind::ShowColumns { name, .. } => {
            format!("SHOW COLUMNS FROM {}", name_sql(name))
        }
        StatementKind::ShowDatabases { .. } => "SHOW DATABASES".into(),
        StatementKind::ShowSettings { .. } => "SHOW SETTINGS".into(),
        StatementKind::ShowProcesslist { .. } => "SHOW PROCESSLIST".into(),
        StatementKind::ExistsTable { name, .. } => format!("EXISTS TABLE {}", name_sql(name)),
        StatementKind::ExistsDatabase { database, .. } => {
            format!("EXISTS DATABASE {}", ident_sql(database))
        }
        StatementKind::Set { settings, .. } => {
            let items: Vec<String> = settings
                .iter()
                .map(|setting| {
                    format!("{} = {}", ident_sql(&setting.name), literal_sql(&setting.value))
                })
                .collect();
            format!("SET {}", items.join(", "))
        }
        StatementKind::RenameTable { pairs, .. } => {
            let items: Vec<String> = pairs
                .iter()
                .map(|pair| format!("{} TO {}", name_sql(&pair.from), name_sql(&pair.to)))
                .collect();
            format!("RENAME TABLE {}", items.join(", "))
        }
        StatementKind::ExchangeTables { first, second, .. } => {
            format!(
                "EXCHANGE TABLES {} AND {}",
                name_sql(first),
                name_sql(second)
            )
        }
        StatementKind::CreateView(create) => {
            let mut text = String::from("CREATE ");
            if create.or_replace {
                text.push_str("OR REPLACE ");
            }
            text.push_str("VIEW ");
            text.push_str(&name_sql(&create.name));
            if create.if_not_exists {
                text.push_str(" IF NOT EXISTS");
            }
            text.push(' ');
            text.push_str(&view_security_sql(&create.security));
            text.push_str(" AS ");
            text.push_str(&select_sql(&create.query));
            text
        }
        StatementKind::CreateMaterializedView(create) => {
            let mut text = String::from("CREATE MATERIALIZED VIEW ");
            text.push_str(&name_sql(&create.name));
            if create.if_not_exists {
                text.push_str(" IF NOT EXISTS");
            }
            if let Some(seconds) = create.refresh_every_seconds {
                text.push_str(&format!(" REFRESH EVERY {seconds} SECOND"));
            }
            text.push_str(" TO ");
            text.push_str(&name_sql(&create.to));
            text.push_str(" AS ");
            text.push_str(&select_sql(&create.query));
            text
        }
        StatementKind::CreateDictionary(create) => {
            let mut text = String::from("CREATE DICTIONARY ");
            text.push_str(&name_sql(&create.name));
            if create.if_not_exists {
                text.push_str(" IF NOT EXISTS");
            }
            text.push_str(" (");
            let columns: Vec<String> = create
                .columns
                .iter()
                .map(|column| column.name.name.clone())
                .collect();
            text.push_str(&columns.join(", "));
            text.push_str(") PRIMARY KEY ");
            text.push_str(&create.primary_key.name);
            text.push_str(" SOURCE(");
            text.push_str(&create.source.source);
            text.push_str(") LAYOUT(");
            text.push_str(&create.layout.layout);
            text.push_str(") LIFETIME(MIN ");
            text.push_str(&create.lifetime.min_seconds.to_string());
            text.push_str(" MAX ");
            text.push_str(&create.lifetime.max_seconds.to_string());
            text.push(')');
            text
        }
        StatementKind::ReloadDictionary(reload) => {
            format!("SYSTEM RELOAD DICTIONARY {}", name_sql(&reload.name))
        }
        StatementKind::CreateIndex(create) => {
            let mut text = String::from("CREATE INDEX ");
            if create.if_not_exists {
                text.push_str("IF NOT EXISTS ");
            }
            text.push_str(&ident_sql(&create.name));
            text.push_str(" ON ");
            text.push_str(&name_sql(&create.table));
            text.push_str(" (");
            text.push_str(&ident_sql(&create.column));
            text.push_str(") TYPE ");
            text.push_str(&create.index_type);
            text.push_str(" GRANULARITY ");
            text.push_str(&create.granularity.to_string());
            text
        }
    }
}

fn codec_sql(codec: &CodecSpec) -> String {
    let body = codec
        .elements
        .iter()
        .map(|element| {
            if element.params.is_empty() {
                element.name.clone()
            } else {
                let params: Vec<String> = element.params.iter().map(|p| p.to_string()).collect();
                format!("{}({})", element.name, params.join(", "))
            }
        })
        .collect::<Vec<_>>()
        .join(", ");
    format!("CODEC({body})")
}

fn create_sql(create: &CreateTable) -> String {
    let mut text = String::from("CREATE TABLE ");
    if create.if_not_exists {
        text.push_str("IF NOT EXISTS ");
    }
    text.push_str(&name_sql(&create.name));
    text.push_str(" (");
    let columns: Vec<String> = create
        .columns
        .iter()
        .map(|column| {
            let mut cell = format!("{} {}", ident_sql(&column.name), column.ty.as_str());
            if let Some(default) = &column.default {
                cell.push_str(&format!(" DEFAULT {}", literal_sql(default)));
            }
            if let Some(codec) = &column.codec {
                cell.push(' ');
                cell.push_str(&codec_sql(codec));
            }
            cell
        })
        .collect();
    text.push_str(columns.join(", ").as_str());
    text.push_str(") ENGINE = ");
    text.push_str(&create.engine.name);
    text.push('(');
    if !create.engine.args.is_empty() {
        let args: Vec<String> = create.engine.args.iter().map(EngineArg::render).collect();
        text.push_str(&args.join(", "));
    }
    text.push(')');
    if let Some(partition) = &create.partition_by {
        text.push_str(&format!(" PARTITION BY {}", partition_sql(partition)));
    }
    if !create.order_by.is_empty() {
        let keys: Vec<String> = create.order_by.iter().map(ident_sql).collect();
        text.push_str(&format!(" ORDER BY ({})", keys.join(", ")));
    }
    if let Some(sample) = &create.sample_by {
        text.push_str(&format!(" SAMPLE BY {}", ident_sql(sample)));
    }
    if !create.ttl.is_empty() {
        let clauses: Vec<String> = create.ttl.iter().map(ttl_clause_sql).collect();
        text.push_str(&format!(" TTL {}", clauses.join(", ")));
    }
    text
}

fn ttl_clause_sql(clause: &TtlClause) -> String {
    let unit = match clause.interval.unit {
        IntervalUnit::Second => "SECOND",
        IntervalUnit::Minute => "MINUTE",
        IntervalUnit::Hour => "HOUR",
        IntervalUnit::Day => "DAY",
        IntervalUnit::Week => "WEEK",
        IntervalUnit::Month => "MONTH",
        IntervalUnit::Year => "YEAR",
    };
    let action = match &clause.action {
        TtlAction::Delete => "DELETE".to_string(),
        TtlAction::Recompress(codec) => format!("RECOMPRESS CODEC('{codec}')"),
        TtlAction::MoveToVolume(volume) => format!("TO VOLUME '{volume}'"),
        TtlAction::MoveToDisk(disk) => format!("TO DISK '{disk}'"),
    };
    format!(
        "{} + INTERVAL {} {} {}",
        ident_sql(&clause.column),
        clause.interval.value,
        unit,
        action
    )
}

fn alter_sql(alter: &AlterTable) -> String {
    let mut text = String::from("ALTER TABLE ");
    if alter.if_exists {
        text.push_str("IF EXISTS ");
    }
    text.push_str(&name_sql(&alter.name));
    let commands: Vec<String> = alter
        .commands
        .iter()
        .map(|command| match command {
            AlterCommand::Update {
                assignments,
                partition,
                predicate,
                ..
            } => {
                let sets: Vec<String> = assignments
                    .iter()
                    .map(|assignment| {
                        format!(
                            "{} = {}",
                            ident_sql(&assignment.column),
                            expr_sql(&assignment.expr)
                        )
                    })
                    .collect();
                let mut command = String::from("UPDATE ");
                command.push_str(&sets.join(", "));
                if let Some(partition) = partition {
                    command.push_str(&format!(" IN PARTITION {}", literal_sql(partition)));
                }
                if let Some(predicate) = predicate {
                    command.push_str(&format!(" WHERE {}", expr_sql(predicate)));
                }
                command
            }
            AlterCommand::Delete {
                partition,
                predicate,
                ..
            } => {
                let mut command = String::from("DELETE");
                if let Some(partition) = partition {
                    command.push_str(&format!(" IN PARTITION {}", literal_sql(partition)));
                }
                command.push_str(&format!(" WHERE {}", expr_sql(predicate)));
                command
            }
            AlterCommand::MaterializeTtl { .. } => "MATERIALIZE TTL".into(),
            AlterCommand::MovePartition {
                partition,
                destination,
                ..
            } => format!(
                "MOVE {} TO {}",
                partition_selector_sql(partition),
                destination_sql(destination)
            ),
            AlterCommand::DetachPartition { partition, .. } => {
                format!("DETACH {}", partition_selector_sql(partition))
            }
            AlterCommand::DropPartition { partition, .. } => {
                format!("DROP {}", partition_selector_sql(partition))
            }
            AlterCommand::AttachPartition { partition, .. } => {
                format!("ATTACH {}", partition_selector_sql(partition))
            }
            AlterCommand::ReplacePartition {
                partition, source, ..
            } => format!("REPLACE {} FROM {}", partition_selector_sql(partition), name_sql(source)),
            AlterCommand::FetchPartition {
                partition, source, ..
            } => format!("FETCH {} FROM {}", partition_selector_sql(partition), name_sql(source)),
            AlterCommand::Projection {
                action, name, query, ..
            } => match action {
                ProjectionAction::Add => format!(
                    "ADD PROJECTION {} ({})",
                    ident_sql(name),
                    query.as_deref().map(select_sql).unwrap_or_default()
                ),
                ProjectionAction::Drop => format!("DROP PROJECTION {}", ident_sql(name)),
                ProjectionAction::Materialize => {
                    format!("MATERIALIZE PROJECTION {}", ident_sql(name))
                }
                ProjectionAction::Clear => format!("CLEAR PROJECTION {}", ident_sql(name)),
            },
            AlterCommand::ModifyColumn {
                column, ty, codec, ..
            } => {
                let mut text = format!("MODIFY COLUMN {} {}", ident_sql(column), type_name_sql(ty));
                if let Some(codec) = codec {
                    text.push(' ');
                    text.push_str(&codec_sql(codec));
                }
                text
            }
        })
        .collect();
    text.push(' ');
    text.push_str(&commands.join(", "));
    text
}

fn insert_sql(insert: &Insert) -> String {
    let mut text = format!("INSERT INTO {}", name_sql(&insert.table));
    if let Some(columns) = &insert.columns {
        let names: Vec<String> = columns.iter().map(ident_sql).collect();
        text.push_str(&format!(" ({})", names.join(", ")));
    }
    match &insert.source {
        InsertSource::Values(rows) => {
            let rows: Vec<String> = rows
                .iter()
                .map(|row| {
                    let cells: Vec<String> = row.iter().map(expr_sql).collect();
                    format!("({})", cells.join(", "))
                })
                .collect();
            text.push_str(" VALUES ");
            text.push_str(&rows.join(", "));
        }
        InsertSource::Select(select) => {
            text.push(' ');
            text.push_str(&select_sql(select));
        }
        InsertSource::Format { format } => {
            text.push_str(&format!(" FORMAT {}", format.as_str()));
        }
    }
    text
}

pub(crate) fn select_sql(select: &Select) -> String {
    let mut parts = Vec::new();
    let mut head = String::from("SELECT ");
    if select.distinct {
        head.push_str("DISTINCT ");
    }
    let items: Vec<String> = select.projection.iter().map(select_item_sql).collect();
    head.push_str(&items.join(", "));
    parts.push(head);
    if !matches!(select.from, FromSource::None) {
        parts.push(format!("FROM {}", from_sql(&select.from)));
    }
    for join in &select.joins {
        let mut text = format!("{} JOIN {}", join_kind_sql(join.kind), from_sql(&join.source));
        if let Some(on) = &join.on {
            text.push_str(&format!(" ON {}", expr_sql(on)));
        }
        parts.push(text);
    }
    if let Some(prewhere) = &select.prewhere {
        parts.push(format!("PREWHERE {}", expr_sql(prewhere)));
    }
    if let Some(filter) = &select.filter {
        parts.push(format!("WHERE {}", expr_sql(filter)));
    }
    if !select.group_by.is_empty() || select.group_all {
        let mut text = String::from("GROUP BY ");
        if select.group_all {
            text.push_str("ALL");
        } else {
            let keys: Vec<String> = select.group_by.iter().map(expr_sql).collect();
            text.push_str(&keys.join(", "));
        }
        match select.group_sets {
            GroupSet::None => {}
            GroupSet::Rollup => text.push_str(" WITH ROLLUP"),
            GroupSet::Cube => text.push_str(" WITH CUBE"),
        }
        parts.push(text);
    }
    if let Some(having) = &select.having {
        parts.push(format!("HAVING {}", expr_sql(having)));
    }
    if !select.order_by.is_empty() {
        let keys: Vec<String> = select.order_by.iter().map(order_item_sql).collect();
        parts.push(format!("ORDER BY {}", keys.join(", ")));
    }
    if let Some(limit) = select.limit {
        parts.push(format!("LIMIT {limit}"));
    }
    if let Some(offset) = select.offset {
        parts.push(format!("OFFSET {offset}"));
    }
    let mut text = parts.join(" ");
    for arm in &select.set_ops {
        text.push(' ');
        text.push_str(set_op_sql(arm.kind));
        text.push(' ');
        text.push_str(&select_sql(&arm.select));
    }
    text
}

fn select_item_sql(item: &SelectItem) -> String {
    match item {
        SelectItem::Wildcard => "*".into(),
        SelectItem::WildcardExcept(names) => {
            let names: Vec<String> = names.iter().map(ident_sql).collect();
            format!("* EXCEPT ({})", names.join(", "))
        }
        SelectItem::WildcardReplace(replacements) => {
            let cells: Vec<String> = replacements
                .iter()
                .map(|(expr, name)| format!("{} AS {}", expr_sql(expr), ident_sql(name)))
                .collect();
            format!("* REPLACE ({})", cells.join(", "))
        }
        SelectItem::Columns(matchers) => {
            let parts: Vec<String> = matchers
                .iter()
                .map(|matcher| match matcher {
                    ColumnMatcher::Regex(pattern) => format!("'{pattern}'"),
                    ColumnMatcher::Name(name) => ident_sql(name),
                })
                .collect();
            format!("COLUMNS({})", parts.join(", "))
        }
        SelectItem::Column { name, alias } => match alias {
            Some(alias) => format!("{} AS {}", ident_sql(name), ident_sql(alias)),
            None => ident_sql(name),
        },
        SelectItem::Expression { expr, alias } => match alias {
            Some(alias) => format!("{} AS {}", expr_sql(expr), ident_sql(alias)),
            None => expr_sql(expr),
        },
    }
}

fn from_sql(source: &FromSource) -> String {
    match source {
        FromSource::Table {
            name,
            alias,
            final_state,
            sample,
        } => {
            let mut text = name_sql(name);
            if *final_state {
                text.push_str(" FINAL");
            }
            if let Some(sample) = sample {
                text.push_str(&format!(" SAMPLE {}", sample.fraction));
            }
            if let Some(alias) = alias {
                text.push_str(&format!(" AS {}", ident_sql(alias)));
            }
            text
        }
        FromSource::Subquery { query, alias } => {
            let mut text = format!("({})", select_sql(query));
            if let Some(alias) = alias {
                text.push_str(&format!(" AS {}", ident_sql(alias)));
            }
            text
        }
        FromSource::TableFunction { name, args, alias } => {
            let args = args
                .iter()
                .map(expr_sql)
                .collect::<Vec<_>>()
                .join(", ");
            let mut text = format!("{}({args})", name_sql(name));
            if let Some(alias) = alias {
                text.push_str(&format!(" AS {}", ident_sql(alias)));
            }
            text
        }
        FromSource::None => String::new(),
    }
}

fn type_name_sql(ty: &TypeName) -> String {
    match ty {
        TypeName::FixedString(len) => format!("FixedString({len})"),
        other => other.as_str().to_string(),
    }
}

fn expr_sql(expr: &Expr) -> String {
    match expr {
        Expr::Literal(literal, _) => literal_sql(literal),
        Expr::Column(name) => name_sql(name),
        Expr::Cast {
            expr, ty, mode, ..
        } => {
            let ty = match ty {
                TypeName::FixedString(len) => format!("FixedString({len})"),
                other => other.as_str().to_string(),
            };
            match mode {
                spacestorage_query::relational::CastMode::Cast => {
                    format!("CAST({} AS {ty})", expr_sql(expr))
                }
                spacestorage_query::relational::CastMode::Accurate => {
                    format!("accurateCast({}, '{ty}')", expr_sql(expr))
                }
                spacestorage_query::relational::CastMode::AccurateOrNull => {
                    format!("accurateCastOrNull({}, '{ty}')", expr_sql(expr))
                }
            }
        }
        Expr::Parameter { name, ty, .. } => {
            let ty = match ty {
                TypeName::FixedString(len) => format!("FixedString({len})"),
                other => other.as_str().to_string(),
            };
            format!("{{{}:{ty}}}", ident_sql(name))
        }
        Expr::Subquery(query, _) => format!("({})", select_sql(query)),
        Expr::Exists {
            subquery, negated, ..
        } => {
            let not = if *negated { "NOT " } else { "" };
            format!("{not}EXISTS ({})", select_sql(subquery))
        }
        Expr::InSubquery {
            expr,
            subquery,
            negated,
            ..
        } => {
            let not = if *negated { "NOT " } else { "" };
            format!("{} {not}IN ({})", expr_sql(expr), select_sql(subquery))
        }
        Expr::Function {
            name,
            params,
            args,
            distinct,
            over,
            ..
        } => {
            let args: Vec<String> = args.iter().map(expr_sql).collect();
            let mut text = ident_sql(name).to_string();
            if !params.is_empty() {
                let params: Vec<String> = params.iter().map(expr_sql).collect();
                text.push_str(&format!("({})", params.join(", ")));
            }
            text.push_str(&format!(
                "({}{})",
                if *distinct { "DISTINCT " } else { "" },
                args.join(", ")
            ));
            if let Some(spec) = over {
                text.push_str(&window_sql(spec));
            }
            text
        }
        Expr::Unary { op, expr, .. } => match op {
            UnaryOp::Neg => format!("-{}", expr_sql(expr)),
            UnaryOp::Not => format!("NOT {}", expr_sql(expr)),
        },
        Expr::Binary {
            op, left, right, ..
        } => format!(
            "({} {} {})",
            expr_sql(left),
            binary_sql(*op),
            expr_sql(right)
        ),
        Expr::Between {
            expr,
            low,
            high,
            negated,
            ..
        } => format!(
            "{} {}BETWEEN {} AND {}",
            expr_sql(expr),
            if *negated { "NOT " } else { "" },
            expr_sql(low),
            expr_sql(high)
        ),
        Expr::InList {
            expr,
            list,
            negated,
            ..
        } => {
            let items: Vec<String> = list.iter().map(expr_sql).collect();
            format!(
                "{} {}IN ({})",
                expr_sql(expr),
                if *negated { "NOT " } else { "" },
                items.join(", ")
            )
        }
    }
}

fn window_sql(spec: &WindowSpec) -> String {
    let mut parts = Vec::new();
    if !spec.partition_by.is_empty() {
        let keys: Vec<String> = spec.partition_by.iter().map(expr_sql).collect();
        parts.push(format!("PARTITION BY {}", keys.join(", ")));
    }
    if !spec.order_by.is_empty() {
        let keys: Vec<String> = spec.order_by.iter().map(order_item_sql).collect();
        parts.push(format!("ORDER BY {}", keys.join(", ")));
    }
    if let Some(frame) = spec.frame {
        let kind = match frame.kind {
            WindowFrameKind::Rows => "ROWS",
            WindowFrameKind::Range => "RANGE",
        };
        parts.push(format!(
            "{kind} BETWEEN {} AND {}",
            frame_bound_sql(frame.start),
            frame_bound_sql(frame.end)
        ));
    }
    format!(" OVER ({})", parts.join(" "))
}

fn frame_bound_sql(bound: WindowFrameBound) -> String {
    match bound {
        WindowFrameBound::UnboundedPreceding => "UNBOUNDED PRECEDING".into(),
        WindowFrameBound::Preceding(value) => format!("{value} PRECEDING"),
        WindowFrameBound::CurrentRow => "CURRENT ROW".into(),
        WindowFrameBound::Following(value) => format!("{value} FOLLOWING"),
        WindowFrameBound::UnboundedFollowing => "UNBOUNDED FOLLOWING".into(),
    }
}

fn order_item_sql(item: &OrderItem) -> String {
    let direction = match item.direction {
        Direction::Asc => "",
        Direction::Desc => " DESC",
    };
    let nulls = match item.nulls {
        NullsOrder::Default => "",
        NullsOrder::First => " NULLS FIRST",
        NullsOrder::Last => " NULLS LAST",
    };
    format!("{}{direction}{nulls}", expr_sql(&item.expr))
}

fn binary_sql(op: BinaryOp) -> &'static str {
    match op {
        BinaryOp::Add => "+",
        BinaryOp::Sub => "-",
        BinaryOp::Mul => "*",
        BinaryOp::Div => "/",
        BinaryOp::Mod => "%",
        BinaryOp::Eq => "=",
        BinaryOp::NotEq => "!=",
        BinaryOp::Lt => "<",
        BinaryOp::LtEq => "<=",
        BinaryOp::Gt => ">",
        BinaryOp::GtEq => ">=",
        BinaryOp::And => "AND",
        BinaryOp::Or => "OR",
    }
}

fn set_op_sql(kind: SetOpKind) -> &'static str {
    match kind {
        SetOpKind::Union => "UNION",
        SetOpKind::UnionAll => "UNION ALL",
        SetOpKind::Intersect => "INTERSECT",
        SetOpKind::Except => "EXCEPT",
    }
}

fn join_kind_sql(kind: JoinType) -> &'static str {
    match kind {
        JoinType::Inner => "INNER",
        JoinType::Left => "LEFT",
        JoinType::Right => "RIGHT",
        JoinType::Full => "FULL",
        JoinType::Cross => "CROSS",
        JoinType::LeftSemi => "LEFT SEMI",
        JoinType::LeftAnti => "LEFT ANTI",
        JoinType::Asof => "ASOF",
    }
}

fn literal_sql(literal: &Literal) -> String {
    match literal {
        Literal::Integer(value) => value.to_string(),
        Literal::Float(value) => value.to_string(),
        Literal::String(value) => format!("'{}'", value.replace('\'', "''")),
        Literal::Date(value) => format!("toDate('{value}')"),
        Literal::DateTime(value) => format!("toDateTime({value})"),
        Literal::Null => "NULL".into(),
        Literal::Array(items) => format!(
            "[{}]",
            items.iter().map(literal_sql).collect::<Vec<_>>().join(", ")
        ),
        Literal::Tuple(items) => format!(
            "({})",
            items.iter().map(literal_sql).collect::<Vec<_>>().join(", ")
        ),
        Literal::Map(pairs) => format!(
            "{{{}}}",
            pairs
                .iter()
                .map(|(key, value)| format!("{}: {}", literal_sql(key), literal_sql(value)))
                .collect::<Vec<_>>()
                .join(", ")
        ),
    }
}

fn name_sql(name: &QualifiedName) -> String {
    name.parts
        .iter()
        .map(ident_sql)
        .collect::<Vec<_>>()
        .join(".")
}

fn ident_sql(ident: &Ident) -> String {
    if ident.quoted || !is_bare_identifier(&ident.name) {
        format!("`{}`", ident.name.replace('`', "``"))
    } else {
        ident.name.clone()
    }
}

fn is_bare_identifier(name: &str) -> bool {
    let mut chars = name.chars();
    match chars.next() {
        Some(first) if first.is_ascii_alphabetic() || first == '_' => {}
        _ => return false,
    }
    chars.all(|c| c.is_ascii_alphanumeric() || c == '_')
}

fn partition_sql(partition: &PartitionExpr) -> String {
    match partition {
        PartitionExpr::ToYYYYMM(column) => format!("toYYYYMM({})", ident_sql(column)),
        PartitionExpr::ToYYYYMMDD(column) => format!("toYYYYMMDD({})", ident_sql(column)),
        PartitionExpr::Column(column) => ident_sql(column),
    }
}
