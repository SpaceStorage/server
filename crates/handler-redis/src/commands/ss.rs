//! Redis `SS.*` vector family (020 T103; FR-130; `contracts/redis-ss.md`).
//!
//! The family is **added** to the complete-product Redis surface: every command
//! translates to a vector op on the wired capability and returns a Redis-native
//! reply. A request naming an unsupported element is refused naming the dialect
//! and the element (FR-132) — never a silent downgrade. Existing `017` commands
//! are untouched.

use std::sync::{Arc, RwLock};

use serde_json::{json, Value};
use spacestorage_protocol_core::DialectElementRefusal;
use spacestorage_query::capability::SharedVectorCapability;
use spacestorage_query::catalog_exec::QueryResult;
use spacestorage_types::{ContainerCatalog, L3Model, StorageModeChoice};

use super::{RedisReply, SessionState};

const VECTOR_TYPE: &str = "vector_collection";

/// The `SS.*` command family this module owns.
pub fn dispatch(session: &SessionState, upper: &str, args: &[&str]) -> Option<RedisReply> {
    match upper {
        "SS.CREATE" | "SS.UPSERT" | "SS.ADD" | "SS.SEARCH" | "SS.KNN" | "SS.GET"
        | "SS.DELETE" | "SS.DEL" | "SS.SCROLL" | "SS.COUNT" | "SS.INFO" | "SS.DESCRIBE"
        | "SS.ALIAS" | "SS.DROP" => Some(run(session, upper, args)),
        _ => None,
    }
}

fn run(session: &SessionState, cmd: &str, args: &[&str]) -> RedisReply {
    let Some(cap) = session.vector.clone() else {
        return refuse(format!("{cmd} (no vector capability wired)"));
    };
    let ns = session.namespace.as_str();
    match cmd {
        "SS.CREATE" => create(&cap, &session.catalog, ns, args),
        "SS.UPSERT" | "SS.ADD" => upsert(&cap, ns, cmd, args),
        "SS.SEARCH" | "SS.KNN" => search(&cap, ns, cmd, args),
        "SS.GET" => get(&cap, ns, args),
        "SS.DELETE" | "SS.DEL" => delete(&cap, ns, cmd, args),
        "SS.SCROLL" => scroll(&cap, ns, args),
        "SS.COUNT" => count(&cap, ns, args),
        "SS.INFO" | "SS.DESCRIBE" => info(&cap, ns, args),
        "SS.ALIAS" => alias(&cap, ns, args),
        "SS.DROP" => drop_collection(&cap, ns, args),
        _ => RedisReply::Error(format!("ERR unknown command '{cmd}'")),
    }
}

/// Refuse a request naming the dialect (`redis`) and the unsupported element.
fn refuse(element: impl Into<String>) -> RedisReply {
    RedisReply::Error(format!(
        "ERR {}",
        DialectElementRefusal::new("redis", element).message()
    ))
}

fn cap_err(cmd: &str, element: &str, e: impl std::fmt::Display) -> RedisReply {
    refuse(format!("{cmd} {element}: {e}"))
}

fn call(
    cap: &SharedVectorCapability,
    ns: &str,
    container: &str,
    op: &str,
    args: &Value,
) -> Result<QueryResult, RedisReply> {
    cap.dispatch(ns, container, VECTOR_TYPE, op, &args.to_string())
        .map_err(|e| RedisReply::Error(format!("ERR {e}")))
}

fn parse_vector(raw: &str) -> Result<Vec<f32>, String> {
    let v: Value = serde_json::from_str(raw).map_err(|e| format!("invalid vector json: {e}"))?;
    v.as_array()
        .ok_or_else(|| "vector must be a JSON array".to_string())?
        .iter()
        .map(|x| x.as_f64().map(|f| f as f32).ok_or("vector element not numeric".to_string()))
        .collect()
}

/// The first named vector of a collection, used when an upsert omits the name.
fn first_vector_name(cap: &SharedVectorCapability, ns: &str, collection: &str) -> Option<String> {
    let out = cap
        .dispatch(ns, collection, VECTOR_TYPE, "vector_describe", "{}")
        .ok()?;
    let blob = out.blob?;
    let v: Value = serde_json::from_slice(&blob).ok()?;
    let body = v.get("$d").cloned().unwrap_or(v);
    body.get("vectors")?
        .as_array()?
        .first()?
        .get("name")?
        .as_str()
        .map(str::to_string)
}

fn create(
    cap: &SharedVectorCapability,
    catalog: &Arc<RwLock<ContainerCatalog>>,
    ns: &str,
    args: &[&str],
) -> RedisReply {
    let (name, vector, dim) = match args {
        [name, vector, dim, ..] => (*name, *vector, *dim),
        _ => {
            return RedisReply::Error(
                "ERR wrong number of arguments for 'ss.create'".into(),
            )
        }
    };
    let dim: u32 = match dim.parse() {
        Ok(d) => d,
        Err(_) => return refuse("SS.CREATE dimension"),
    };
    let metric = args.get(3).copied().unwrap_or("cosine");
    let datatype = args.get(4).copied().unwrap_or("float32");
    let index = args.get(5).copied().unwrap_or("plain");
    let body = json!({"vectors": [{
        "name": vector,
        "dimension": dim,
        "metric": metric,
        "datatype": datatype,
        "index": index,
    }]});
    match call(cap, ns, name, "vector_create", &body) {
        Ok(_) => {
            // Register the container in the shared catalog so the collection is
            // visible/describable/searchable through the other dialects (FR-133).
            let _ = catalog.write().expect("catalog").create(
                ns,
                name,
                L3Model::VectorCollection,
                false,
                None,
                StorageModeChoice::Persistent,
            );
            RedisReply::Ok
        }
        Err(e) => cap_err("SS.CREATE", name, reply_err(e)),
    }
}

fn upsert(cap: &SharedVectorCapability, ns: &str, cmd: &str, args: &[&str]) -> RedisReply {
    let (collection, id, vector_raw) = match args {
        [collection, id, vector_raw, ..] => (*collection, *id, *vector_raw),
        _ => return RedisReply::Error(format!("ERR wrong number of arguments for '{}'", cmd.to_ascii_lowercase())),
    };
    let vector = match parse_vector(vector_raw) {
        Ok(v) => v,
        Err(detail) => return refuse(format!("{cmd} {detail}")),
    };
    let vector_name = match first_vector_name(cap, ns, collection) {
        Some(n) => n,
        None => return refuse(format!("{cmd} collection '{collection}' has no named vector")),
    };
    let mut point = json!({"id": id, "vector_name": vector_name, "vector": vector});
    if let Some(payload) = args.get(3) {
        match serde_json::from_str::<Value>(payload) {
            Ok(Value::Null) => {}
            Ok(v) => point["payload"] = v,
            Err(e) => return refuse(format!("{cmd} payload: {e}")),
        }
    }
    let body = json!({"points": [point]});
    match call(cap, ns, collection, "vector_upsert", &body) {
        Ok(_) => RedisReply::Ok,
        Err(e) => cap_err(cmd, collection, reply_err(e)),
    }
}

fn search(cap: &SharedVectorCapability, ns: &str, cmd: &str, args: &[&str]) -> RedisReply {
    let (collection, vector, query_raw) = match args {
        [collection, vector, query_raw, ..] => (*collection, *vector, *query_raw),
        _ => return RedisReply::Error(format!("ERR wrong number of arguments for '{}'", cmd.to_ascii_lowercase())),
    };
    let query = match parse_vector(query_raw) {
        Ok(v) => v,
        Err(detail) => return refuse(format!("{cmd} {detail}")),
    };
    let mut limit = 10usize;
    let mut with_payload = true;
    let mut with_vector = false;
    let mut exact = false;
    let mut hnsw_ef: Option<u32> = None;
    let mut filter: Option<Value> = None;
    let mut i = 3;
    while i < args.len() {
        match args[i].to_ascii_uppercase().as_str() {
            "LIMIT" => {
                limit = match args.get(i + 1).and_then(|s| s.parse().ok()) {
                    Some(n) => n,
                    None => return refuse(format!("{cmd} LIMIT")),
                };
                i += 2;
            }
            "EF" => {
                hnsw_ef = args.get(i + 1).and_then(|s| s.parse().ok());
                i += 2;
            }
            "FILTER" => {
                let raw = match args.get(i + 1) {
                    Some(r) => *r,
                    None => return refuse(format!("{cmd} FILTER")),
                };
                let parsed: Value = match serde_json::from_str(raw) {
                    Ok(v) => v,
                    Err(e) => return refuse(format!("{cmd} FILTER: {e}")),
                };
                // A script filter has no vector wire form (FR-132).
                if parsed.get("script").is_some() {
                    return refuse(format!("{cmd} filter.script"));
                }
                filter = Some(parsed);
                i += 2;
            }
            "WITHPAYLOAD" => {
                with_payload = true;
                i += 1;
            }
            "WITHVECTOR" => {
                with_vector = true;
                i += 1;
            }
            "EXACT" => {
                exact = true;
                i += 1;
            }
            other => return refuse(format!("{cmd} option {other}")),
        }
    }
    let mut body = json!({
        "vector_name": vector,
        "query": query,
        "limit": limit,
        "with_payload": with_payload,
        "with_vector": with_vector,
        "exact": exact,
        "hnsw_ef": hnsw_ef,
    });
    // Only include `filter` when one was supplied: a present `null` has no vector
    // wire form and the engine would refuse it (FR-132).
    if let Some(f) = filter {
        body["filter"] = f;
    }
    let out = match call(cap, ns, collection, "knn", &body) {
        Ok(o) => o,
        Err(e) => return cap_err(cmd, collection, reply_err(e)),
    };
    render_hits(&out)
}

/// Redis-native encoding of a search result: an array of `[id, score]` pairs.
fn render_hits(out: &QueryResult) -> RedisReply {
    let mut entries = Vec::new();
    for row in &out.rows {
        let id = row.first().and_then(|x| x.clone()).unwrap_or_default();
        let score = row.get(1).and_then(|x| x.clone()).unwrap_or_default();
        entries.push(RedisReply::Array(vec![
            RedisReply::Bulk(Some(id.into_bytes())),
            RedisReply::Bulk(Some(score.into_bytes())),
        ]));
    }
    RedisReply::Array(entries)
}

fn get(cap: &SharedVectorCapability, ns: &str, args: &[&str]) -> RedisReply {
    let (collection, id) = match args {
        [collection, id, ..] => (*collection, *id),
        _ => return RedisReply::Error("ERR wrong number of arguments for 'ss.get'".into()),
    };
    match call(cap, ns, collection, "vector_get", &json!({"ids": [id]})) {
        Ok(out) => match out.rows.first().and_then(|r| r.get(1).cloned()).flatten() {
            Some(payload) => RedisReply::Bulk(Some(payload.into_bytes())),
            None => RedisReply::Bulk(None),
        },
        Err(e) => cap_err("SS.GET", collection, reply_err(e)),
    }
}

fn delete(cap: &SharedVectorCapability, ns: &str, cmd: &str, args: &[&str]) -> RedisReply {
    let (collection, id) = match args {
        [collection, id, ..] => (*collection, *id),
        _ => return RedisReply::Error(format!("ERR wrong number of arguments for '{}'", cmd.to_ascii_lowercase())),
    };
    match call(cap, ns, collection, "vector_delete", &json!({"ids": [id]})) {
        Ok(out) => {
            let n = out
                .rows
                .first()
                .and_then(|r| r.first())
                .and_then(|v| v.as_deref())
                .and_then(|s| s.parse::<i64>().ok())
                .unwrap_or(0);
            RedisReply::Integer(n)
        }
        Err(e) => cap_err(cmd, collection, reply_err(e)),
    }
}

fn scroll(cap: &SharedVectorCapability, ns: &str, args: &[&str]) -> RedisReply {
    let collection = match args.first() {
        Some(c) => *c,
        None => return RedisReply::Error("ERR wrong number of arguments for 'ss.scroll'".into()),
    };
    let mut limit = 10usize;
    let mut offset = 0usize;
    let mut i = 1;
    while i < args.len() {
        match args[i].to_ascii_uppercase().as_str() {
            "LIMIT" => {
                limit = args.get(i + 1).and_then(|s| s.parse().ok()).unwrap_or(10);
                i += 2;
            }
            "OFFSET" => {
                offset = args.get(i + 1).and_then(|s| s.parse().ok()).unwrap_or(0);
                i += 2;
            }
            other => return refuse(format!("SS.SCROLL option {other}")),
        }
    }
    match call(
        cap,
        ns,
        collection,
        "vector_scroll",
        &json!({"offset": offset, "limit": limit}),
    ) {
        Ok(out) => RedisReply::Array(
            out.rows
                .iter()
                .filter_map(|r| r.first().and_then(|x| x.clone()))
                .map(|id| RedisReply::Bulk(Some(id.into_bytes())))
                .collect(),
        ),
        Err(e) => cap_err("SS.SCROLL", collection, reply_err(e)),
    }
}

fn count(cap: &SharedVectorCapability, ns: &str, args: &[&str]) -> RedisReply {
    let collection = match args.first() {
        Some(c) => *c,
        None => return RedisReply::Error("ERR wrong number of arguments for 'ss.count'".into()),
    };
    match call(cap, ns, collection, "vector_count", &json!({})) {
        Ok(out) => {
            let n = out
                .rows
                .first()
                .and_then(|r| r.first())
                .and_then(|v| v.as_deref())
                .and_then(|s| s.parse::<i64>().ok())
                .unwrap_or(0);
            RedisReply::Integer(n)
        }
        Err(e) => cap_err("SS.COUNT", collection, reply_err(e)),
    }
}

fn info(cap: &SharedVectorCapability, ns: &str, args: &[&str]) -> RedisReply {
    let collection = match args.first() {
        Some(c) => *c,
        None => return RedisReply::Error("ERR wrong number of arguments for 'ss.info'".into()),
    };
    match call(cap, ns, collection, "vector_describe", &json!({})) {
        Ok(out) => match out.blob {
            Some(bytes) => RedisReply::Bulk(Some(bytes)),
            None => RedisReply::Bulk(None),
        },
        Err(e) => cap_err("SS.INFO", collection, reply_err(e)),
    }
}

fn alias(cap: &SharedVectorCapability, ns: &str, args: &[&str]) -> RedisReply {
    let (alias_name, collection) = match args {
        [alias_name, collection, ..] => (*alias_name, *collection),
        _ => return RedisReply::Error("ERR wrong number of arguments for 'ss.alias'".into()),
    };
    let repoint = args.iter().any(|a| a.eq_ignore_ascii_case("REPOINT"));
    let body = json!({"alias": alias_name, "collection": collection, "repoint": repoint});
    match call(cap, ns, collection, "vector_alias", &body) {
        Ok(_) => RedisReply::Ok,
        Err(e) => cap_err("SS.ALIAS", collection, reply_err(e)),
    }
}

fn drop_collection(cap: &SharedVectorCapability, ns: &str, args: &[&str]) -> RedisReply {
    let collection = match args.first() {
        Some(c) => *c,
        None => return RedisReply::Error("ERR wrong number of arguments for 'ss.drop'".into()),
    };
    match call(cap, ns, collection, "vector_drop", &json!({})) {
        Ok(_) => RedisReply::Integer(1),
        Err(e) => cap_err("SS.DROP", collection, reply_err(e)),
    }
}

/// Extract the engine error message from a reply wrapper (already `ERR …`).
fn reply_err(e: RedisReply) -> String {
    match e {
        RedisReply::Error(s) => s,
        other => format!("{other:?}"),
    }
}
