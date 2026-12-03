//! The field-datatype registry (`T071`/`T072`, `FR-OS-401`/`FR-OS-406`/`FR-OS-408`/`FR-OS-415`).
//!
//! One registry, one row per datatype. Every other layer — mapping parsing,
//! segment building, `_field_caps` and the query/aggregation checks — consults a
//! row instead of special-casing a name. A row carries the capabilities the
//! engine really has (`doc_values`, `index`, `sortable`, `aggregatable`,
//! `searchable`) and an [`Availability`] that says whether the datatype is
//! served end-to-end or refused by name until its increment lands.
//!
//! The canonical set is the append-only segment type table of
//! `contracts/segment-format-v1.md` §6 (ids 1–33) plus the three mapping names
//! that need their own future segment type (`ip_range`, `search_as_you_type`,
//! `histogram`, ids 34–36, appended per §6). `flattened` and `dense_vector` are
//! accepted spelling aliases of `flat_object` and `knn_vector`.
//!
//! An unknown name is refused as [`SearchError::UnknownFieldType`] naming both
//! the type and the field; the registry never invents a default.

use crate::error::SearchError;

/// Stable identity of a field datatype.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub enum FieldDatatype {
    Text,
    MatchOnlyText,
    Keyword,
    ConstantKeyword,
    Wildcard,
    Long,
    Integer,
    Short,
    Byte,
    Double,
    Float,
    HalfFloat,
    ScaledFloat,
    UnsignedLong,
    Date,
    DateNanos,
    Boolean,
    Ip,
    Binary,
    GeoPoint,
    GeoShape,
    Object,
    Nested,
    Join,
    RankFeature,
    RankFeatures,
    Completion,
    TokenCount,
    Percolator,
    FlatObject,
    Alias,
    KnnVector,
    Derived,
    IpRange,
    SearchAsYouType,
    Histogram,
}

/// The historical name of the registry identity; kept so every existing import
/// keeps working without a second hierarchy.
pub type FieldTypeId = FieldDatatype;

impl FieldDatatype {
    /// The canonical wire/mapping name.
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Text => "text",
            Self::MatchOnlyText => "match_only_text",
            Self::Keyword => "keyword",
            Self::ConstantKeyword => "constant_keyword",
            Self::Wildcard => "wildcard",
            Self::Long => "long",
            Self::Integer => "integer",
            Self::Short => "short",
            Self::Byte => "byte",
            Self::Double => "double",
            Self::Float => "float",
            Self::HalfFloat => "half_float",
            Self::ScaledFloat => "scaled_float",
            Self::UnsignedLong => "unsigned_long",
            Self::Date => "date",
            Self::DateNanos => "date_nanos",
            Self::Boolean => "boolean",
            Self::Ip => "ip",
            Self::Binary => "binary",
            Self::GeoPoint => "geo_point",
            Self::GeoShape => "geo_shape",
            Self::Object => "object",
            Self::Nested => "nested",
            Self::Join => "join",
            Self::RankFeature => "rank_feature",
            Self::RankFeatures => "rank_features",
            Self::Completion => "completion",
            Self::TokenCount => "token_count",
            Self::Percolator => "percolator",
            Self::FlatObject => "flat_object",
            Self::Alias => "alias",
            Self::KnnVector => "knn_vector",
            Self::Derived => "derived",
            Self::IpRange => "ip_range",
            Self::SearchAsYouType => "search_as_you_type",
            Self::Histogram => "histogram",
        }
    }

    /// Resolve a mapping name, including the accepted spelling aliases.
    pub fn from_name(name: &str) -> Option<Self> {
        if let Some(row) = FIELD_TYPES.iter().find(|row| row.name == name) {
            return Some(row.id);
        }
        match name {
            "flattened" => Some(Self::FlatObject),
            "dense_vector" => Some(Self::KnnVector),
            _ => None,
        }
    }

    /// True for the numeric types the query engine scores and sorts.
    ///
    /// The widened numeric family (`short` … `unsigned_long`) is numeric by
    /// documentation but is still refused at create-index until its own query
    /// depth lands; `is_numeric` therefore describes the served family.
    pub fn is_numeric(self) -> bool {
        matches!(
            self,
            Self::Long | Self::Integer | Self::Double | Self::Float
        )
    }

    /// True for the two structure-only container types.
    pub fn is_object_like(self) -> bool {
        matches!(self, Self::Object | Self::Nested)
    }

    /// The type's declared capabilities.
    pub fn capabilities(self) -> &'static FieldType {
        FIELD_TYPES
            .iter()
            .find(|row| row.id == self)
            .expect("every FieldDatatype has a registry row")
    }

    /// The documented availability of this datatype.
    pub fn availability(self) -> Availability {
        self.capabilities().availability
    }

    /// Whether the datatype is served end-to-end.
    pub fn is_ready(self) -> bool {
        self.availability() == Availability::Ready
    }
}

impl std::fmt::Display for FieldDatatype {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.as_str())
    }
}

/// When — and with which capability-matrix row — a declared datatype is served.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Availability {
    /// Served end-to-end by this build.
    Ready,
    /// Declared and validated, but create-index refuses it by name until the
    /// named increment lands; the row says why.
    Later { increment: u8, row: &'static str },
}

/// The capabilities a datatype declares.
///
/// Field order is deliberate: `id`/`name` identify the row, the booleans are the
/// capabilities `_field_caps` and the query layer read, and `availability` says
/// whether those capabilities are served yet.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct FieldType {
    pub id: FieldDatatype,
    /// The canonical mapping name.
    pub name: &'static str,
    /// Columnar doc values are built for this type.
    pub doc_values: bool,
    /// Norms (field-length) are recorded, so BM25 can score the field.
    pub norms: bool,
    /// The field is indexed as terms.
    pub index: bool,
    /// The legal `index_options` values; empty when the field has no term
    /// dictionary of its own.
    pub index_options: &'static [&'static str],
    /// The field can appear in a query clause.
    pub searchable: bool,
    /// The field can back a bucket/metric aggregation.
    pub aggregatable: bool,
    /// The field can be used by `sort` (it has usable doc values).
    pub sortable: bool,
    /// Served now, or refused by name until an increment lands.
    pub availability: Availability,
}

const READY: Availability = Availability::Ready;

macro_rules! row {
    ($id:ident, $name:literal, dv $dv:literal, norms $norms:literal, index $index:literal,
     options $options:expr, search $search:literal, agg $agg:literal, sort $sort:literal,
     availability $availability:expr) => {
        FieldType {
            id: FieldDatatype::$id,
            name: $name,
            doc_values: $dv,
            norms: $norms,
            index: $index,
            index_options: $options,
            searchable: $search,
            aggregatable: $agg,
            sortable: $sort,
            availability: $availability,
        }
    };
}

const SCALAR_OPTIONS: &[&str] = &["docs"];
const KEYWORD_OPTIONS: &[&str] = &["docs", "freqs"];
const TEXT_OPTIONS: &[&str] = &["docs", "freqs", "positions", "offsets"];
const NO_OPTIONS: &[&str] = &[];

use Availability::Later;

/// The canonical datatype table, in segment type-id order.
///
/// The last three rows append ids 34–36 (`contracts/segment-format-v1.md` §6:
/// "a new type appends the next id"). Rows for later-increment datatypes are
/// `Later` and create-index refuses them by name with the named row.
pub const FIELD_TYPES: &[FieldType] = &[
    row!(Text, "text", dv false, norms true, index true, options TEXT_OPTIONS, search true, agg false, sort false, availability READY),
    row!(MatchOnlyText, "match_only_text", dv false, norms false, index true, options TEXT_OPTIONS, search true, agg false, sort false, availability Later { increment: 2, row: "OS-D4-004" }),
    row!(Keyword, "keyword", dv true, norms false, index true, options KEYWORD_OPTIONS, search true, agg true, sort true, availability READY),
    row!(ConstantKeyword, "constant_keyword", dv true, norms false, index true, options KEYWORD_OPTIONS, search true, agg false, sort false, availability READY),
    row!(Wildcard, "wildcard", dv true, norms false, index true, options KEYWORD_OPTIONS, search true, agg false, sort false, availability READY),
    row!(Long, "long", dv true, norms false, index true, options SCALAR_OPTIONS, search true, agg true, sort true, availability READY),
    row!(Integer, "integer", dv true, norms false, index true, options SCALAR_OPTIONS, search true, agg true, sort true, availability READY),
    row!(Short, "short", dv true, norms false, index true, options SCALAR_OPTIONS, search true, agg true, sort true, availability Later { increment: 2, row: "OS-D4-004" }),
    row!(Byte, "byte", dv true, norms false, index true, options SCALAR_OPTIONS, search true, agg true, sort true, availability Later { increment: 2, row: "OS-D4-004" }),
    row!(Double, "double", dv true, norms false, index true, options SCALAR_OPTIONS, search true, agg true, sort true, availability READY),
    row!(Float, "float", dv true, norms false, index true, options SCALAR_OPTIONS, search true, agg true, sort true, availability READY),
    row!(HalfFloat, "half_float", dv true, norms false, index true, options SCALAR_OPTIONS, search true, agg true, sort true, availability Later { increment: 2, row: "OS-D4-004" }),
    row!(ScaledFloat, "scaled_float", dv true, norms false, index true, options SCALAR_OPTIONS, search true, agg true, sort true, availability Later { increment: 2, row: "OS-D4-004" }),
    row!(UnsignedLong, "unsigned_long", dv true, norms false, index true, options SCALAR_OPTIONS, search true, agg true, sort true, availability Later { increment: 2, row: "OS-D4-004" }),
    row!(Date, "date", dv true, norms false, index true, options SCALAR_OPTIONS, search true, agg true, sort true, availability READY),
    row!(DateNanos, "date_nanos", dv true, norms false, index true, options SCALAR_OPTIONS, search true, agg true, sort true, availability READY),
    row!(Boolean, "boolean", dv true, norms false, index true, options SCALAR_OPTIONS, search true, agg true, sort true, availability READY),
    row!(Ip, "ip", dv true, norms false, index true, options SCALAR_OPTIONS, search true, agg true, sort true, availability READY),
    row!(Binary, "binary", dv false, norms false, index false, options NO_OPTIONS, search false, agg false, sort false, availability READY),
    row!(GeoPoint, "geo_point", dv true, norms false, index true, options SCALAR_OPTIONS, search true, agg true, sort true, availability Later { increment: 6, row: "OS-D4-004" }),
    row!(GeoShape, "geo_shape", dv false, norms false, index true, options SCALAR_OPTIONS, search true, agg false, sort false, availability Later { increment: 6, row: "OS-D4-004" }),
    row!(Object, "object", dv false, norms false, index false, options NO_OPTIONS, search false, agg false, sort false, availability READY),
    row!(Nested, "nested", dv false, norms false, index false, options NO_OPTIONS, search false, agg false, sort false, availability READY),
    row!(Join, "join", dv true, norms false, index true, options KEYWORD_OPTIONS, search true, agg true, sort true, availability Later { increment: 2, row: "OS-D4-004" }),
    row!(RankFeature, "rank_feature", dv true, norms false, index true, options SCALAR_OPTIONS, search true, agg true, sort true, availability Later { increment: 2, row: "OS-D4-004" }),
    row!(RankFeatures, "rank_features", dv true, norms false, index true, options KEYWORD_OPTIONS, search true, agg true, sort true, availability Later { increment: 2, row: "OS-D4-004" }),
    row!(Completion, "completion", dv false, norms false, index true, options NO_OPTIONS, search true, agg false, sort false, availability Later { increment: 2, row: "OS-D6-010" }),
    row!(TokenCount, "token_count", dv true, norms false, index true, options SCALAR_OPTIONS, search true, agg true, sort true, availability Later { increment: 2, row: "OS-D4-004" }),
    row!(Percolator, "percolator", dv false, norms false, index false, options NO_OPTIONS, search false, agg false, sort false, availability Later { increment: 2, row: "OS-D4-004" }),
    row!(FlatObject, "flat_object", dv true, norms false, index true, options KEYWORD_OPTIONS, search true, agg true, sort true, availability Later { increment: 2, row: "OS-D4-004" }),
    row!(Alias, "alias", dv false, norms false, index false, options NO_OPTIONS, search true, agg true, sort false, availability READY),
    row!(KnnVector, "knn_vector", dv false, norms false, index true, options NO_OPTIONS, search true, agg false, sort false, availability READY),
    row!(Derived, "derived", dv false, norms false, index false, options NO_OPTIONS, search true, agg true, sort false, availability Later { increment: 2, row: "OS-D4-004" }),
    row!(IpRange, "ip_range", dv true, norms false, index true, options KEYWORD_OPTIONS, search true, agg true, sort true, availability Later { increment: 6, row: "OS-D4-004" }),
    row!(SearchAsYouType, "search_as_you_type", dv false, norms false, index true, options TEXT_OPTIONS, search true, agg false, sort false, availability Later { increment: 2, row: "OS-D6-010" }),
    row!(Histogram, "histogram", dv false, norms false, index true, options NO_OPTIONS, search false, agg false, sort false, availability Later { increment: 3, row: "OS-D7-001" }),
];

/// Additive datatype registry: the rows above, looked up by name.
#[derive(Debug, Clone, Copy, Default)]
pub struct FieldTypeRegistry;

impl FieldTypeRegistry {
    /// The built-in registry.
    pub const fn new() -> Self {
        Self
    }

    /// Every registered canonical row.
    pub fn iter(&self) -> impl Iterator<Item = &'static FieldType> {
        FIELD_TYPES.iter()
    }

    /// Look a type up by name (aliases included).
    pub fn get(&self, name: &str) -> Option<&'static FieldType> {
        FieldDatatype::from_name(name).map(FieldDatatype::capabilities)
    }

    /// Resolve a type or refuse with the offending name and field.
    pub fn resolve(&self, field: &str, name: &str) -> Result<&'static FieldType, SearchError> {
        self.get(name).ok_or_else(|| SearchError::UnknownFieldType {
            ty: name.to_string(),
            field: field.to_string(),
        })
    }

    /// Resolve a [`FieldDatatype`] back to its row.
    pub fn get_by_id(&self, id: FieldDatatype) -> &'static FieldType {
        id.capabilities()
    }

    /// Number of registered canonical types.
    pub fn len(&self) -> usize {
        FIELD_TYPES.len()
    }

    pub fn is_empty(&self) -> bool {
        FIELD_TYPES.is_empty()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// T071: every canonical datatype resolves to a distinct id and its row is
    /// self-consistent.
    #[test]
    fn all_datatypes_resolve_to_distinct_rows() {
        let registry = FieldTypeRegistry::new();
        // 33 append-only segment ids plus the three appended mapping-only names.
        assert_eq!(registry.len(), 36);
        let mut ids = Vec::new();
        for row in registry.iter() {
            assert_eq!(FieldDatatype::from_name(row.name), Some(row.id));
            assert_eq!(row.id.as_str(), row.name);
            assert_eq!(row.id.capabilities(), row);
            assert!(!ids.contains(&row.id), "duplicate id for {}", row.name);
            ids.push(row.id);
            // Every documented type name in `FR-OS-401` is present.
        }
        assert_eq!(ids.len(), 36);

        for name in [
            "text", "keyword", "long", "integer", "short", "byte", "double", "float",
            "half_float", "scaled_float", "unsigned_long", "date", "date_nanos", "boolean",
            "ip", "binary", "geo_point", "geo_shape", "object", "nested", "join",
            "rank_feature", "rank_features", "completion", "token_count", "percolator",
            "flat_object", "alias", "knn_vector", "derived", "constant_keyword", "wildcard",
            "ip_range", "search_as_you_type", "histogram",
        ] {
            assert!(registry.get(name).is_some(), "{name} is not registered");
        }

        // Accepted spelling aliases resolve to the same row.
        assert_eq!(
            registry.get("flattened").map(|row| row.id),
            Some(FieldDatatype::FlatObject)
        );
        assert_eq!(
            registry.get("dense_vector").map(|row| row.id),
            Some(FieldDatatype::KnnVector)
        );
    }

    /// T071: each row declares the documented capabilities.
    #[test]
    fn capabilities_are_declared_per_datatype() {
        let registry = FieldTypeRegistry::new();
        let text = registry.get("text").unwrap();
        assert!(!text.doc_values);
        assert!(text.norms);
        assert!(text.index);
        assert!(text.searchable);
        assert!(!text.aggregatable);
        assert!(!text.sortable);
        assert_eq!(text.index_options, TEXT_OPTIONS);

        let keyword = registry.get("keyword").unwrap();
        assert!(keyword.doc_values);
        assert!(!keyword.norms);
        assert!(keyword.aggregatable);
        assert!(keyword.sortable);
        assert_eq!(keyword.index_options, KEYWORD_OPTIONS);

        for name in [
            "long", "integer", "double", "float", "date", "boolean", "ip",
        ] {
            let row = registry.get(name).unwrap();
            assert!(row.doc_values, "{name} doc_values");
            assert!(!row.norms, "{name} norms");
            assert!(row.index && row.searchable && row.aggregatable && row.sortable, "{name}");
            assert_eq!(row.index_options, SCALAR_OPTIONS, "{name}");
        }

        for name in ["object", "nested"] {
            let row = registry.get(name).unwrap();
            assert!(!row.doc_values && !row.norms && !row.index);
            assert!(!row.searchable && !row.aggregatable && !row.sortable, "{name}");
            assert!(row.index_options.is_empty());
        }

        // A binary field is stored only: no index, no doc values, no sort.
        let binary = registry.get("binary").unwrap();
        assert!(!binary.doc_values && !binary.index && !binary.searchable);
        assert!(!binary.aggregatable && !binary.sortable);

        // Every later-declared row names the increment and capability row that
        // will serve it, and no Ready row carries one.
        for row in registry.iter() {
            match (row.availability, row.id) {
                (Availability::Ready, id) => assert!(id.is_ready()),
                (Availability::Later { increment, row: capability }, _) => {
                    assert!(increment >= 2, "{}", row.name);
                    assert!(capability.starts_with("OS-D"), "{}", row.name);
                    assert!(!row.id.is_ready());
                }
            }
        }

        assert!(FieldDatatype::Long.is_numeric());
        assert!(!FieldDatatype::Keyword.is_numeric());
        assert!(FieldDatatype::Object.is_object_like());
    }

    /// T071: an unknown type is refused, naming the type and the field.
    #[test]
    fn unknown_type_is_refused_naming_type_and_field() {
        let error = FieldTypeRegistry::new()
            .resolve("title", "half_floated")
            .unwrap_err();
        assert_eq!(
            error,
            SearchError::UnknownFieldType {
                ty: "half_floated".into(),
                field: "title".into(),
            }
        );
        assert!(error.to_string().contains("half_floated"));
        assert!(error.to_string().contains("title"));
        assert_eq!(error.code(), "mapper_parsing_exception");
    }
}
