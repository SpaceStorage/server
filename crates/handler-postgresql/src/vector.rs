//! Native pgvector-style PostgreSQL vector surface (020 T104/T110; FR-131/FR-132/
//! FR-133; `contracts/postgresql-pgvector.md`).
//!
//! The handler intercepts pgvector DDL/DML/SELECT statements *before* the generic
//! SQL lowering and maps them onto the shared `vector_collection` capability — the
//! same collections/points/ops the ES, Redis, and generic `TypeOp` dialects reach,
//! so a table created here is visible/describable/searchable through the others
//! (FR-130/FR-133). A statement it does not recognise falls through to the normal
//! SQL path unchanged (FR-134).
//!
//! An element with no vector wire form — an unknown index access method, an
//! operator whose metric contradicts the collection's declared metric, a filter
//! with no payload form — is refused naming the dialect (`postgresql`) and the
//! element (FR-132); never a silent downgrade.
//!
//! ## Supported surface
//!
//! - Types: `vector(d)`, `halfvec(d)` (float16), `sparsevec(d)` (sparse index). The
//!   option-less metric default is `euclid`; an explicit metric may be given as a
//!   second type argument (`vector(d, cosine)`, `halfvec(d, dot)`, …) — the
//!   contract's "metric/datatype option", the only way to fix a non-L2 metric at
//!   creation since the engine freezes the metric on the named vector.
//! - Operators (score order preserved): `<->` euclid, `<=>` cosine, `<#>` dot
//!   (negative inner product), `<+>` manhattan.
//! - Index access methods: `USING hnsw` / `USING ivfflat` with the pgvector ops
//!   classes (`vector_l2_ops`/`vector_cosine_ops`/`vector_ip_ops`/`vector_l1_ops`).

use serde_json::{Value, json};
use spacestorage_protocol_core::DialectElementRefusal;
use spacestorage_query::capability::SharedVectorCapability;
use spacestorage_query::catalog_exec::QueryResult;
use spacestorage_types::{L3Model, StorageModeChoice};

use crate::sql::{ExecError, ExecResult, SharedCatalog};
use crate::wire::FEATURE_NOT_SUPPORTED;

/// A refusal naming the dialect (`postgresql`) and the unsupported element.
fn refuse(element: impl Into<String>) -> ExecError {
    ExecError {
        sqlstate: FEATURE_NOT_SUPPORTED.into(),
        message: DialectElementRefusal::new("postgresql", element).message(),
    }
}

/// A capability error surfaced as a PostgreSQL execution error (message intact).
fn cap_error(e: impl std::fmt::Display) -> ExecError {
    ExecError {
        sqlstate: FEATURE_NOT_SUPPORTED.into(),
        message: e.to_string(),
    }
}

/// Intercept a pgvector statement, or `None` to fall through to the normal SQL
/// path (FR-134). Only a statement that names a vector collection/type is
/// intercepted, so catalog DDL/scans/COPY are untouched.
pub(crate) fn execute_vector_statement(
    catalog: &SharedCatalog,
    namespace: &str,
    sql: &str,
    vector: &SharedVectorCapability,
) -> Option<Result<ExecResult, ExecError>> {
    let stmt = sql.trim().trim_end_matches(';').trim();
    let lower = stmt.to_ascii_lowercase();
    if lower.starts_with("create table") {
        create_table(catalog, namespace, stmt, vector)
    } else if lower.starts_with("create index") || lower.starts_with("create unique index") {
        create_index(namespace, stmt, vector)
    } else if lower.starts_with("insert into") {
        insert(namespace, stmt, vector)
    } else if lower.starts_with("select") {
        select(namespace, stmt, vector)
    } else if lower.starts_with("drop table") {
        drop_table(catalog, namespace, stmt, vector)
    } else {
        None
    }
}

/// The named vectors of a collection as reported by `vector_describe`, or `None`
/// when the container is not a vector collection (fall through).
fn describe_vectors(
    vector: &SharedVectorCapability,
    namespace: &str,
    container: &str,
) -> Option<Vec<Value>> {
    let out = vector
        .dispatch(
            namespace,
            container,
            "vector_collection",
            "vector_describe",
            "{}",
        )
        .ok()?;
    let blob = out.blob?;
    let envelope: Value = serde_json::from_slice(&blob).ok()?;
    let body = envelope.get("$d").cloned().unwrap_or(envelope);
    body.get("vectors").and_then(Value::as_array).cloned()
}

/// The metric declared on a named vector, canonicalised.
fn vector_metric(vectors: &[Value], name: &str) -> Option<String> {
    vectors
        .iter()
        .find(|v| {
            v.get("name")
                .and_then(Value::as_str)
                .map(|n| n.eq_ignore_ascii_case(name))
                == Some(true)
        })
        .and_then(|v| v.get("metric").and_then(Value::as_str))
        .map(str::to_string)
}

// ---------------------------------------------------------------------------
// CREATE TABLE
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum VectorKind {
    Dense,
    Half,
    Sparse,
}

impl VectorKind {
    fn datatype(self) -> &'static str {
        match self {
            VectorKind::Half => "float16",
            _ => "float32",
        }
    }

    fn index(self) -> &'static str {
        match self {
            VectorKind::Sparse => "sparse",
            _ => "plain",
        }
    }
}

struct VectorColumn {
    name: String,
    kind: VectorKind,
    dim: u32,
    metric: Option<String>,
}

fn create_table(
    catalog: &SharedCatalog,
    namespace: &str,
    stmt: &str,
    vector: &SharedVectorCapability,
) -> Option<Result<ExecResult, ExecError>> {
    let rest = stmt["create table".len()..].trim_start();
    let rest = strip_prefix_ci(rest, "if not exists").unwrap_or(rest);
    let (table, rest) = take_token(rest);
    if table.is_empty() {
        return None;
    }
    let open = rest.find('(')?;
    let close = matching_paren(&rest, open)?;
    let inside = &rest[open + 1..close];

    let mut cols = Vec::new();
    for def in split_top_level(inside) {
        if let Some((kind, dim, metric)) = find_vector_type(&def) {
            let (name, _) = take_token(&def);
            if !name.is_empty() {
                cols.push(VectorColumn {
                    name,
                    kind,
                    dim,
                    metric,
                });
            }
        }
    }
    if cols.is_empty() {
        return None; // ordinary CREATE TABLE — let the SQL path handle it
    }

    let mut vectors = Vec::new();
    for col in &cols {
        let metric = match &col.metric {
            None => "euclid".to_string(),
            Some(m) => match spacestorage_types::VectorMetric::parse(m) {
                Some(metric) => metric.canonical().to_string(),
                None => return Some(Err(refuse(format!("vector metric `{m}`")))),
            },
        };
        vectors.push(json!({
            "name": col.name,
            "dimension": col.dim,
            "metric": metric,
            "datatype": col.kind.datatype(),
            "index": col.kind.index(),
        }));
    }
    let args = json!({ "vectors": vectors });
    if let Err(e) = vector.dispatch(
        namespace,
        &table,
        "vector_collection",
        "vector_create",
        &args.to_string(),
    ) {
        return Some(Err(cap_error(e)));
    }
    // Register in the shared catalog so the collection is visible through the
    // other dialects (FR-133 / SC-009).
    let _ = catalog.write().expect("catalog").create(
        namespace,
        &table,
        L3Model::VectorCollection,
        false,
        None,
        StorageModeChoice::Persistent,
    );
    Some(Ok(ExecResult {
        tag: "CREATE TABLE".into(),
        columns: vec![],
        rows: vec![],
    }))
}

// ---------------------------------------------------------------------------
// INSERT INTO
// ---------------------------------------------------------------------------

fn insert(
    namespace: &str,
    stmt: &str,
    vector: &SharedVectorCapability,
) -> Option<Result<ExecResult, ExecError>> {
    let rest = stmt["insert into".len()..].trim_start();
    let (table, rest) = take_token(rest);
    let named = describe_vectors(vector, namespace, &table)?;
    let names: Vec<String> = named
        .iter()
        .filter_map(|v| v.get("name").and_then(Value::as_str).map(str::to_string))
        .collect();
    if names.is_empty() {
        return None;
    }

    let values_pos = find_ci(&rest, "values")?;
    let cols_part = rest[..values_pos].trim();
    let rows_part = &rest[values_pos + "values".len()..];
    let columns: Vec<String> = if cols_part.is_empty() {
        Vec::new()
    } else {
        let open = cols_part.find('(')?;
        let close = matching_paren(cols_part, open)?;
        split_top_level(&cols_part[open + 1..close])
    };
    let row_groups = parse_value_groups(rows_part)?;
    let mut points = Vec::new();
    let mut count = 0usize;
    for group in row_groups {
        let values = split_top_level(&group);
        let mut id: Option<String> = None;
        let mut payload = serde_json::Map::new();
        let mut assigned: Vec<(String, Vec<f32>)> = Vec::new();

        if columns.is_empty() {
            // Order: [id, <named vectors in declaration order>].
            let first = values.first()?;
            id = Some(unquote(first));
            for (i, name) in names.iter().enumerate() {
                if let Some(raw) = values.get(i + 1) {
                    match parse_vector_literal(raw) {
                        Ok(v) => assigned.push((name.clone(), v)),
                        Err(e) => return Some(Err(e)),
                    }
                }
            }
        } else {
            if columns.len() != values.len() {
                return Some(Err(refuse("INSERT column/value count")));
            }
            for (col, raw) in columns.iter().zip(values.iter()) {
                let lc = col.trim().trim_matches('"').to_ascii_lowercase();
                if lc == "id" {
                    id = Some(unquote(raw));
                } else if let Some(name) = names.iter().find(|n| n.eq_ignore_ascii_case(&lc)) {
                    match parse_vector_literal(raw) {
                        Ok(v) => assigned.push((name.clone(), v)),
                        Err(e) => return Some(Err(e)),
                    }
                } else {
                    payload.insert(col.trim().trim_matches('"').to_string(), parse_literal(raw));
                }
            }
        }

        let Some(id) = id else {
            return Some(Err(refuse("INSERT (missing id column)")));
        };
        if assigned.is_empty() {
            return Some(Err(refuse("INSERT (missing vector column)")));
        }
        for (name, vec) in assigned {
            let mut point = json!({ "id": id, "vector_name": name, "vector": vec });
            if !payload.is_empty() {
                point["payload"] = Value::Object(payload.clone());
            }
            points.push(point);
            count += 1;
        }
    }

    let body = json!({ "points": points });
    if let Err(e) = vector.dispatch(
        namespace,
        &table,
        "vector_collection",
        "vector_upsert",
        &body.to_string(),
    ) {
        return Some(Err(cap_error(e)));
    }
    Some(Ok(ExecResult {
        tag: format!("INSERT 0 {count}"),
        columns: vec![],
        rows: vec![],
    }))
}

// ---------------------------------------------------------------------------
// SELECT … ORDER BY <col> <op> '<vec>' LIMIT k
// ---------------------------------------------------------------------------

fn select(
    namespace: &str,
    stmt: &str,
    vector: &SharedVectorCapability,
) -> Option<Result<ExecResult, ExecError>> {
    let from_pos = find_ci(stmt, " from ")?;
    let after_from = &stmt[from_pos + " from ".len()..];
    let (table, _) = take_token(after_from);
    let named = describe_vectors(vector, namespace, &table)?;

    let order_pos = find_ci(stmt, "order by")?;
    let after_order = &stmt[order_pos + "order by".len()..];
    // The order clause ends at LIMIT (if any).
    let clause_end = find_ci(after_order, "limit").unwrap_or(after_order.len());
    let clause = &after_order[..clause_end];
    let (col, op, literal) = parse_order_by(clause)?; // None → not a vector query

    let metric = op_metric(op);
    match vector_metric(&named, &col) {
        Some(declared) if declared == metric => {}
        Some(declared) => {
            return Some(Err(refuse(format!(
                "operator `{op}` (collection metric `{declared}`)"
            ))));
        }
        None => return Some(Err(refuse(format!("vector column `{col}`")))),
    }
    let query = match parse_vector_literal(&literal) {
        Ok(q) => q,
        Err(e) => return Some(Err(e)),
    };

    let limit = match find_ci(after_order, "limit") {
        Some(p) => {
            let tail = &after_order[p + "limit".len()..];
            let (tok, _) = take_token(tail);
            tok.trim().parse::<usize>().unwrap_or(10)
        }
        None => 10,
    };

    let mut body = json!({
        "vector_name": col,
        "query": query,
        "limit": limit,
        "offset": 0,
        "with_payload": true,
        "with_vector": false,
        "exact": false,
    });

    // A simple `WHERE field = literal` lower to the payload filter model; anything
    // richer has no PostgreSQL vector wire form here (FR-132) — refuse, never
    // silently ignore the predicate.
    if let Some(where_pos) = find_ci(stmt, "where") {
        let where_end = order_pos;
        let cond = stmt[where_pos + "where".len()..where_end].trim();
        match parse_equality_filter(cond) {
            Ok(filter) => body["filter"] = filter,
            Err(e) => return Some(Err(e)),
        }
    }

    let out = match vector.dispatch(
        namespace,
        &table,
        "vector_collection",
        "knn",
        &body.to_string(),
    ) {
        Ok(o) => o,
        Err(e) => return Some(Err(cap_error(e))),
    };
    let projection = &stmt["select".len()..from_pos];
    Some(render_select(projection, &out))
}

/// Parse `<col> <op> <literal>` from an `ORDER BY` clause; `None` when no vector
/// operator is present (the statement is an ordinary SELECT).
fn parse_order_by(clause: &str) -> Option<(String, &'static str, String)> {
    for op in ["<->", "<=>", "<#>", "<+>"] {
        if let Some(i) = clause.find(op) {
            let col = clause[..i].trim().trim_matches('"').to_string();
            let rest = clause[i + op.len()..].trim();
            // Trim an optional `::type` cast on the literal.
            let literal = rest.split("::").next().unwrap_or(rest).trim().to_string();
            return Some((col, op, literal));
        }
    }
    None
}

/// The metric an operator implies (`contracts/postgresql-pgvector.md` §2).
fn op_metric(op: &str) -> &'static str {
    match op {
        "<->" => "euclid",
        "<=>" => "cosine",
        "<#>" => "dot",
        "<+>" => "manhattan",
        _ => "euclid",
    }
}

/// Lower a single `field = literal` predicate to the canonical `match` filter.
fn parse_equality_filter(cond: &str) -> Result<Value, ExecError> {
    let cond = cond.trim();
    if cond.is_empty() {
        return Err(refuse("WHERE"));
    }
    if cond.to_ascii_lowercase().contains(" and ") || cond.to_ascii_lowercase().contains(" or ") {
        return Err(refuse("WHERE (compound predicate)"));
    }
    let Some(eq) = cond.find('=') else {
        return Err(refuse("WHERE"));
    };
    // Reject `<>`, `>=`, `<=`, `!=`.
    let around = &cond[..=eq];
    if around.ends_with("<>") || around.ends_with(">=") || around.ends_with("<=") {
        return Err(refuse("WHERE (comparison operator)"));
    }
    let field = cond[..eq].trim().trim_matches('"').to_string();
    let value = parse_literal(cond[eq + 1..].trim());
    if field.is_empty() {
        return Err(refuse("WHERE"));
    }
    Ok(json!({ "match": { "field": field, "value": value } }))
}

fn render_select(projection: &str, out: &QueryResult) -> Result<ExecResult, ExecError> {
    let envelope: Value = out
        .blob
        .as_ref()
        .and_then(|b| serde_json::from_slice(b).ok())
        .unwrap_or(Value::Null);
    let results = envelope
        .get("$d")
        .and_then(|d| d.get("results"))
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();

    let projection = projection.trim();
    let columns: Vec<String> = if projection == "*" || projection.is_empty() {
        vec!["id".into(), "score".into()]
    } else {
        split_top_level(projection)
            .into_iter()
            .map(|p| p.trim().to_ascii_lowercase())
            .collect()
    };

    let mut rows = Vec::new();
    for r in &results {
        let mut row = Vec::new();
        for col in &columns {
            let val = match col.as_str() {
                "id" => r.get("id").and_then(Value::as_str).map(str::to_string),
                "score" | "distance" => r.get("score").map(|s| s.to_string()),
                "payload" => r.get("payload").map(|p| p.to_string()),
                _ => None,
            };
            row.push(val);
        }
        rows.push(row);
    }
    Ok(ExecResult {
        tag: format!("SELECT {}", rows.len()),
        columns,
        rows,
    })
}

// ---------------------------------------------------------------------------
// CREATE INDEX … USING <method>
// ---------------------------------------------------------------------------

fn create_index(
    namespace: &str,
    stmt: &str,
    vector: &SharedVectorCapability,
) -> Option<Result<ExecResult, ExecError>> {
    let on_pos = find_ci(stmt, " on ").or_else(|| find_ci(stmt, " on("))?;
    let after_on = &stmt[on_pos + " on ".len()..];
    let (table, rest) = take_token(after_on);
    // Not a vector collection → let the ordinary CREATE INDEX path handle it.
    let named = describe_vectors(vector, namespace, &table)?;

    let Some(using_pos) = find_ci(&rest, "using") else {
        return Some(Err(refuse("CREATE INDEX (missing USING)")));
    };
    let after_using = &rest[using_pos + "using".len()..];
    let (method, after_method) = take_token(after_using);
    let method = method.to_ascii_lowercase();
    if method != "hnsw" && method != "ivfflat" {
        return Some(Err(refuse(format!("index access method `{method}`"))));
    }

    // The ops class in the parenthesized column list fixes (and must match) the
    // collection's metric: `vector_l2_ops`/`vector_cosine_ops`/`vector_ip_ops`/
    // `vector_l1_ops`.
    if let Some(open) = after_method.find('(') {
        if let Some(close) = matching_paren(&after_method, open) {
            let inside = &after_method[open + 1..close];
            for part in split_top_level(inside) {
                for (ops, metric) in [
                    ("vector_l2_ops", "euclid"),
                    ("vector_cosine_ops", "cosine"),
                    ("vector_ip_ops", "dot"),
                    ("vector_l1_ops", "manhattan"),
                ] {
                    if part.to_ascii_lowercase().contains(ops) {
                        let col = part
                            .to_ascii_lowercase()
                            .replace(ops, "")
                            .trim()
                            .to_string();
                        match vector_metric(&named, &col) {
                            Some(declared) if declared == metric => {}
                            Some(declared) => {
                                return Some(Err(refuse(format!(
                                    "index ops class `{ops}` (collection metric `{declared}`)"
                                ))));
                            }
                            None => return Some(Err(refuse(format!("index ops class `{ops}`")))),
                        }
                    }
                }
            }
        }
    }

    Some(Ok(ExecResult {
        tag: "CREATE INDEX".into(),
        columns: vec![],
        rows: vec![],
    }))
}

// ---------------------------------------------------------------------------
// DROP TABLE
// ---------------------------------------------------------------------------

fn drop_table(
    catalog: &SharedCatalog,
    namespace: &str,
    stmt: &str,
    vector: &SharedVectorCapability,
) -> Option<Result<ExecResult, ExecError>> {
    let rest = stmt["drop table".len()..].trim_start();
    let rest = strip_prefix_ci(rest, "if exists").unwrap_or(rest);
    let (table, _) = take_token(rest);
    describe_vectors(vector, namespace, &table)?;
    let _ = vector.dispatch(namespace, &table, "vector_collection", "vector_drop", "{}");
    let _ = catalog
        .write()
        .expect("catalog")
        .drop_container(namespace, &table);
    Some(Ok(ExecResult {
        tag: "DROP TABLE".into(),
        columns: vec![],
        rows: vec![],
    }))
}

// ---------------------------------------------------------------------------
// Lexical helpers
// ---------------------------------------------------------------------------

/// The first whitespace-delimited token (a leading `"` starts a quoted
/// identifier) and the remainder.
fn take_token(s: &str) -> (String, String) {
    let s = s.trim_start();
    if let Some(stripped) = s.strip_prefix('"') {
        if let Some(end) = stripped.find('"') {
            let tok = stripped[..end].to_string();
            let rest = stripped[end + 1..].trim_start().to_string();
            return (tok, rest);
        }
    }
    match s.find(char::is_whitespace) {
        Some(i) => (s[..i].to_string(), s[i..].trim_start().to_string()),
        None => (s.to_string(), String::new()),
    }
}

/// Case-insensitive prefix strip; returns the remainder (case preserved).
fn strip_prefix_ci<'a>(s: &'a str, prefix: &str) -> Option<&'a str> {
    if s.len() >= prefix.len() && s[..prefix.len()].eq_ignore_ascii_case(prefix) {
        Some(s[prefix.len()..].trim_start())
    } else {
        None
    }
}

/// Case-insensitive substring position (`needle` must be ASCII lowercase).
fn find_ci(haystack: &str, needle: &str) -> Option<usize> {
    haystack.to_ascii_lowercase().find(needle)
}

/// Index of the `)` matching the `(` at `open`, honouring quoted strings.
fn matching_paren(s: &str, open: usize) -> Option<usize> {
    let bytes = s.as_bytes();
    let mut depth = 0i32;
    let mut in_str = false;
    let mut i = open;
    while i < bytes.len() {
        let c = bytes[i];
        if in_str {
            if c == b'\'' {
                if i + 1 < bytes.len() && bytes[i + 1] == b'\'' {
                    i += 2;
                    continue;
                }
                in_str = false;
            }
        } else if c == b'\'' {
            in_str = true;
        } else if c == b'(' {
            depth += 1;
        } else if c == b')' {
            depth -= 1;
            if depth == 0 {
                return Some(i);
            }
        }
        i += 1;
    }
    None
}

/// Split a comma-separated list at top level, honouring parentheses and quotes.
fn split_top_level(s: &str) -> Vec<String> {
    let chars: Vec<char> = s.chars().collect();
    let mut out = Vec::new();
    let mut cur = String::new();
    let mut depth = 0i32;
    let mut in_str = false;
    let mut i = 0;
    while i < chars.len() {
        let c = chars[i];
        if in_str {
            cur.push(c);
            if c == '\'' {
                if i + 1 < chars.len() && chars[i + 1] == '\'' {
                    cur.push('\'');
                    i += 2;
                    continue;
                }
                in_str = false;
            }
            i += 1;
            continue;
        }
        match c {
            '\'' => {
                in_str = true;
                cur.push(c);
            }
            '(' => {
                depth += 1;
                cur.push(c);
            }
            ')' => {
                depth -= 1;
                cur.push(c);
            }
            ',' if depth == 0 => {
                let t = cur.trim().to_string();
                if !t.is_empty() {
                    out.push(t);
                }
                cur.clear();
            }
            _ => cur.push(c),
        }
        i += 1;
    }
    let t = cur.trim().to_string();
    if !t.is_empty() {
        out.push(t);
    }
    out
}

/// Split `( <v>, … ), ( <v>, … )` into the inner value lists.
fn parse_value_groups(s: &str) -> Option<Vec<String>> {
    let s = s.trim();
    let mut out = Vec::new();
    let mut i = 0;
    let bytes = s.as_bytes();
    while i < bytes.len() {
        if bytes[i] == b'(' {
            let close = matching_paren(s, i)?;
            out.push(s[i + 1..close].to_string());
            i = close + 1;
        } else if bytes[i].is_ascii_whitespace() || bytes[i] == b',' {
            i += 1;
        } else {
            return None;
        }
    }
    Some(out)
}

/// Detect a pgvector column type: `vector(d)`, `halfvec(d)`, `sparsevec(d)`, with
/// an optional metric as the second argument.
fn find_vector_type(def: &str) -> Option<(VectorKind, u32, Option<String>)> {
    let lower = def.to_ascii_lowercase();
    for (kw, kind) in [
        ("sparsevec", VectorKind::Sparse),
        ("halfvec", VectorKind::Half),
        ("vector", VectorKind::Dense),
    ] {
        let Some(pos) = lower.find(kw) else { continue };
        if pos > 0 {
            let prev = lower.as_bytes()[pos - 1];
            if prev.is_ascii_alphanumeric() || prev == b'_' {
                continue;
            }
        }
        let kw_end = pos + kw.len();
        let rest = &def[kw_end..];
        let nows = rest.trim_start();
        if !nows.starts_with('(') {
            continue;
        }
        let open = kw_end + (rest.len() - nows.len());
        let close = matching_paren(def, open)?;
        let parts = split_top_level(&def[open + 1..close]);
        let dim: u32 = parts.first()?.trim().parse().ok()?;
        let metric = parts
            .get(1)
            .map(|m| m.trim().to_string())
            .filter(|m| !m.is_empty());
        return Some((kind, dim, metric));
    }
    None
}

/// Strip single quotes (with `''` escape) or double quotes from a literal.
fn unquote(s: &str) -> String {
    let t = s.trim();
    if t.len() >= 2 && t.starts_with('\'') && t.ends_with('\'') {
        t[1..t.len() - 1].replace("''", "'")
    } else {
        t.trim_matches('"').to_string()
    }
}

/// A JSON value for a SQL literal (number/bool/quoted string/JSON array).
fn parse_literal(s: &str) -> Value {
    let t = s.trim();
    let t = t.split("::").next().unwrap_or(t).trim();
    if t.eq_ignore_ascii_case("null") {
        return Value::Null;
    }
    if t.eq_ignore_ascii_case("true") {
        return Value::Bool(true);
    }
    if t.eq_ignore_ascii_case("false") {
        return Value::Bool(false);
    }
    if (t.starts_with('\'') && t.ends_with('\'')) || (t.starts_with('"') && t.ends_with('"')) {
        return Value::String(unquote(t));
    }
    if let Ok(n) = t.parse::<i64>() {
        return json!(n);
    }
    if let Ok(n) = t.parse::<f64>() {
        return json!(n);
    }
    if t.starts_with('[') || t.starts_with('{') {
        if let Ok(v) = serde_json::from_str::<Value>(t) {
            return v;
        }
    }
    Value::String(t.to_string())
}

/// Parse a dense/sparse vector literal `'[1,2,3]'` into `f32`s.
fn parse_vector_literal(s: &str) -> Result<Vec<f32>, ExecError> {
    let inner = unquote(s.trim());
    let inner = inner.split("::").next().unwrap_or(&inner).trim();
    let value: Value = serde_json::from_str(inner)
        .map_err(|_| refuse(format!("vector literal `{}`", s.trim())))?;
    value
        .as_array()
        .ok_or_else(|| refuse(format!("vector literal `{}`", s.trim())))?
        .iter()
        .map(|x| {
            x.as_f64()
                .map(|f| f as f32)
                .ok_or_else(|| refuse(format!("vector literal `{}`", s.trim())))
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn finds_pgvector_types_with_optional_metric() {
        assert_eq!(
            find_vector_type("embedding vector(768)"),
            Some((VectorKind::Dense, 768, None))
        );
        assert_eq!(
            find_vector_type("e halfvec(4, cosine)"),
            Some((VectorKind::Half, 4, Some("cosine".into())))
        );
        assert_eq!(
            find_vector_type("s sparsevec(3)"),
            Some((VectorKind::Sparse, 3, None))
        );
        assert_eq!(find_vector_type("id text"), None);
        assert_eq!(find_vector_type("v vector_norm(4)"), None);
    }

    #[test]
    fn parses_operator_and_metric() {
        let (col, op, lit) = parse_order_by(" embedding <#> '[1,2,3]' ").unwrap();
        assert_eq!(col, "embedding");
        assert_eq!(op, "<#>");
        assert_eq!(op_metric(op), "dot");
        assert_eq!(lit, "'[1,2,3]'");
        assert!(parse_order_by(" id").is_none());
    }

    #[test]
    fn splits_columns_and_value_groups() {
        assert_eq!(
            split_top_level("id text, embedding vector(4)"),
            vec!["id text".to_string(), "embedding vector(4)".to_string()]
        );
        assert_eq!(
            parse_value_groups("('a','[1,2]'), ('b','[3,4]')").unwrap(),
            vec!["'a','[1,2]'".to_string(), "'b','[3,4]'".to_string()]
        );
        assert_eq!(
            parse_vector_literal("'[1, 2, 3]'").unwrap(),
            vec![1.0, 2.0, 3.0]
        );
    }
}
