//! Typed vector `TypeOp` mapping shared by every dialect surface (020 T105;
//! FR-130; `contracts/typeop-generic.md`).
//!
//! A dialect handler carries an operation name and args; this module lowers them
//! to a **typed** [`VectorTypeOp`] rather than a free-form string, and builds the
//! canonical `vector_search/knn_args` payload the engine consumes. It also
//! provides the dialect-cannot-express refusal naming the dialect and the
//! unsupported element (FR-132) — never a silent downgrade.

use serde_json::{Value, json};

/// The typed vector operation a dialect `TypeOp` lowers to
/// (`contracts/typeop-generic.md` §2).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum VectorTypeOp {
    /// `nearest` — pure top-k, no filter.
    Nearest,
    /// `filtered_knn` — top-k with a payload filter.
    FilteredKnn,
    /// `knn` — the general nearest op (filter permitted).
    Knn,
    /// `vector_upsert` — point/vector upsert (lifecycle).
    VectorUpsert,
    /// `vector_delete` — delete by id/filter (lifecycle).
    VectorDelete,
    /// `vector_update` — update vectors/payload (lifecycle).
    VectorUpdate,
    /// `vector_describe` — collection description.
    VectorDescribe,
}

impl VectorTypeOp {
    /// Every typed op, in declaration order.
    pub const ALL: &'static [VectorTypeOp] = &[
        VectorTypeOp::Nearest,
        VectorTypeOp::FilteredKnn,
        VectorTypeOp::Knn,
        VectorTypeOp::VectorUpsert,
        VectorTypeOp::VectorDelete,
        VectorTypeOp::VectorUpdate,
        VectorTypeOp::VectorDescribe,
    ];

    /// Parse a dialect-supplied operation name. Case-insensitive; `vector_add`
    /// and `vector_del` are accepted aliases of upsert/delete.
    pub fn from_op(op: &str) -> Option<Self> {
        match op.trim().to_ascii_lowercase().as_str() {
            "nearest" => Some(VectorTypeOp::Nearest),
            "filtered_knn" | "filtered-knn" => Some(VectorTypeOp::FilteredKnn),
            "knn" => Some(VectorTypeOp::Knn),
            "vector_upsert" | "vector_add" => Some(VectorTypeOp::VectorUpsert),
            "vector_delete" | "vector_del" => Some(VectorTypeOp::VectorDelete),
            "vector_update" => Some(VectorTypeOp::VectorUpdate),
            "vector_describe" | "vector_info" => Some(VectorTypeOp::VectorDescribe),
            _ => None,
        }
    }

    /// The canonical wire name of this op.
    pub fn as_str(&self) -> &'static str {
        match self {
            VectorTypeOp::Nearest => "nearest",
            VectorTypeOp::FilteredKnn => "filtered_knn",
            VectorTypeOp::Knn => "knn",
            VectorTypeOp::VectorUpsert => "vector_upsert",
            VectorTypeOp::VectorDelete => "vector_delete",
            VectorTypeOp::VectorUpdate => "vector_update",
            VectorTypeOp::VectorDescribe => "vector_describe",
        }
    }

    /// Whether this op answers a nearest search (dispatches to the engine's
    /// registered search op set).
    pub fn is_search(&self) -> bool {
        matches!(
            self,
            VectorTypeOp::Nearest | VectorTypeOp::FilteredKnn | VectorTypeOp::Knn
        )
    }

    /// The engine operation name for a search op, or `None` for a lifecycle op.
    pub fn engine_op(&self) -> Option<&'static str> {
        self.is_search().then(|| self.as_str())
    }
}

/// A typed, canonical `vector_search/knn_args` request built from a dialect's
/// generic fields (`contracts/typeop-generic.md` §2). Serialises to exactly the
/// payload the engine's `search_request_from_args` accepts.
#[derive(Debug, Clone, PartialEq)]
pub struct KnnArgs {
    pub vector_name: String,
    pub query: Vec<f32>,
    pub limit: usize,
    pub offset: usize,
    pub with_payload: bool,
    pub with_vector: bool,
    pub hnsw_ef: Option<u32>,
    pub exact: bool,
    pub filter: Option<Value>,
    pub score_threshold: Option<f32>,
}

impl KnnArgs {
    /// A minimal nearest request: a named vector, a dense query, and a limit.
    pub fn nearest(vector_name: impl Into<String>, query: Vec<f32>, limit: usize) -> Self {
        Self {
            vector_name: vector_name.into(),
            query,
            limit,
            offset: 0,
            with_payload: true,
            with_vector: false,
            hnsw_ef: None,
            exact: false,
            filter: None,
            score_threshold: None,
        }
    }

    /// Attach a canonical filter object (filter ops without a wire form are
    /// refused by the dialect before this point — FR-132).
    pub fn with_filter(mut self, filter: Value) -> Self {
        self.filter = Some(filter);
        self
    }

    /// Serialise to the canonical bare args payload.
    pub fn to_canonical(&self) -> Value {
        let mut obj = serde_json::Map::new();
        obj.insert("vector_name".into(), json!(self.vector_name));
        obj.insert("query".into(), json!(self.query));
        obj.insert("limit".into(), json!(self.limit));
        obj.insert("offset".into(), json!(self.offset));
        obj.insert("with_payload".into(), json!(self.with_payload));
        obj.insert("with_vector".into(), json!(self.with_vector));
        obj.insert("exact".into(), json!(self.exact));
        if let Some(ef) = self.hnsw_ef {
            obj.insert("hnsw_ef".into(), json!(ef));
        }
        if let Some(threshold) = self.score_threshold {
            obj.insert("score_threshold".into(), json!(threshold));
        }
        if let Some(filter) = &self.filter {
            obj.insert("filter".into(), filter.clone());
        }
        Value::Object(obj)
    }

    /// The canonical args payload as a compact JSON string.
    pub fn to_canonical_string(&self) -> String {
        self.to_canonical().to_string()
    }
}

/// A dialect `TypeOp` lowered to the engine operation name and its canonical
/// args payload (`contracts/typeop-generic.md` §1/§2). A dialect handler carries
/// the op name and args; [`lower_vector_typeop`] maps them to the typed internal
/// op rather than a free-form string.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LoweredVectorOp {
    /// The canonical engine operation (e.g. `knn`, `vector_upsert`).
    pub engine_op: String,
    /// The canonical args payload the engine consumes (unchanged when already
    /// canonical; empty for a bare `TypeOp`).
    pub canonical_args: String,
}

/// Lower a dialect-supplied operation name and args to the typed engine op
/// (`contracts/typeop-generic.md` §1). An operation outside the typed set is
/// refused naming the **dialect** and the **operation** (FR-010/FR-132) — never
/// executed as a different op.
pub fn lower_vector_typeop(
    dialect: &'static str,
    op: &str,
    args: &str,
) -> Result<LoweredVectorOp, DialectElementRefusal> {
    let typed = VectorTypeOp::from_op(op)
        .ok_or_else(|| DialectElementRefusal::new(dialect, format!("type op `{op}`")))?;
    let canonical_args = if args.trim().is_empty() {
        String::new()
    } else {
        let value: Value = serde_json::from_str(args).map_err(|e| {
            DialectElementRefusal::new(dialect, format!("type op `{op}` args: {e}"))
        })?;
        // A search op carries the canonical `vector_search/knn_args` payload; a
        // lifecycle op carries the canonical args object. Both are re-emitted as
        // the bare object form the engine accepts — no dialect-private encoding.
        let body = value.get("$d").cloned().unwrap_or(value);
        body.to_string()
    };
    Ok(LoweredVectorOp {
        engine_op: typed.as_str().to_string(),
        canonical_args,
    })
}

/// A dialect cannot express a requested element: a named refusal identifying the
/// **dialect** and the **unsupported element** (FR-132). Never a silent
/// downgrade and never a different operation (R31).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DialectElementRefusal {
    /// The dialect name (`elasticsearch`, `redis`, `postgresql`, `cassandra`, …).
    pub dialect: &'static str,
    /// The unsupported element (parameter/operator/filter field).
    pub element: String,
}

impl DialectElementRefusal {
    pub fn new(dialect: &'static str, element: impl Into<String>) -> Self {
        Self {
            dialect,
            element: element.into(),
        }
    }

    /// The refusal message. Names both the dialect and the element so a negative
    /// conformance case can assert on each.
    pub fn message(&self) -> String {
        format!(
            "dialect {} cannot express element: {}",
            self.dialect, self.element
        )
    }

    /// The `021` taxonomy name of this refusal (`FR-074`): a dialect element with
    /// no engine expression is always `DialectUnsupported { dialect, element }`.
    pub fn taxonomy_name(&self) -> &'static str {
        "dialect_unsupported"
    }

    /// The structured naming form `dialect_unsupported: dialect=… element=…`,
    /// which is the rendering `spacestorage_timeseries::TimeseriesError::DialectUnsupported`
    /// uses, so a dialect reply and an engine refusal read the same.
    pub fn taxonomy_message(&self) -> String {
        format!(
            "{}: dialect={} element={}",
            self.taxonomy_name(),
            self.dialect,
            self.element
        )
    }
}

impl std::fmt::Display for DialectElementRefusal {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.message())
    }
}

impl std::error::Error for DialectElementRefusal {}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_every_typed_op_and_aliases() {
        assert_eq!(VectorTypeOp::from_op("KNN"), Some(VectorTypeOp::Knn));
        assert_eq!(
            VectorTypeOp::from_op("nearest"),
            Some(VectorTypeOp::Nearest)
        );
        assert_eq!(
            VectorTypeOp::from_op("filtered_knn"),
            Some(VectorTypeOp::FilteredKnn)
        );
        assert_eq!(
            VectorTypeOp::from_op("vector_add"),
            Some(VectorTypeOp::VectorUpsert)
        );
        assert_eq!(
            VectorTypeOp::from_op("vector_del"),
            Some(VectorTypeOp::VectorDelete)
        );
        assert_eq!(
            VectorTypeOp::from_op("vector_info"),
            Some(VectorTypeOp::VectorDescribe)
        );
        assert_eq!(VectorTypeOp::from_op("teleport"), None);
    }

    #[test]
    fn search_ops_map_to_engine_op_names() {
        assert_eq!(VectorTypeOp::Nearest.engine_op(), Some("nearest"));
        assert_eq!(VectorTypeOp::Knn.engine_op(), Some("knn"));
        assert!(!VectorTypeOp::VectorUpsert.is_search());
        assert_eq!(VectorTypeOp::VectorUpsert.engine_op(), None);
    }

    #[test]
    fn knn_args_round_trip_to_canonical_payload() {
        let args = KnnArgs::nearest("embedding", vec![1.0, 0.0, 0.0], 5)
            .with_filter(json!({"match": {"field": "genre", "value": "a"}}));
        let v = args.to_canonical();
        assert_eq!(v["vector_name"], "embedding");
        assert_eq!(v["query"], json!([1.0, 0.0, 0.0]));
        assert_eq!(v["limit"], 5);
        assert_eq!(v["with_payload"], true);
        assert_eq!(v["with_vector"], false);
        assert!(v.get("filter").is_some());
        // The engine accepts the very same payload (bare object form).
        let parsed: Value = serde_json::from_str(&args.to_canonical_string()).unwrap();
        assert_eq!(parsed["vector_name"], "embedding");
    }

    #[test]
    fn refusal_names_dialect_and_element() {
        let refusal = DialectElementRefusal::new("cassandra", "filter operator `regex`");
        let msg = refusal.message();
        assert!(msg.contains("cassandra"), "{msg}");
        assert!(msg.contains("regex"), "{msg}");
        assert_eq!(refusal.to_string(), msg);
    }

    #[test]
    fn lowering_types_the_op_and_normalises_the_payload() {
        let lowered = lower_vector_typeop(
            "clickhouse",
            "knn",
            r#"{"$d":{"vector_name":"dense","query":[1,0],"limit":2}}"#,
        )
        .expect("knn lowers");
        assert_eq!(lowered.engine_op, "knn");
        let parsed: Value = serde_json::from_str(&lowered.canonical_args).unwrap();
        assert_eq!(parsed["vector_name"], "dense");
        assert_eq!(parsed["limit"], 2);
        assert!(parsed.get("$d").is_none(), "envelope unwrapped");

        // An unknown op is refused naming the dialect and the op element.
        let refusal = lower_vector_typeop("s3", "teleport", "{}").unwrap_err();
        assert_eq!(refusal.dialect, "s3");
        assert!(refusal.element.contains("teleport"), "{}", refusal.element);
    }
}
