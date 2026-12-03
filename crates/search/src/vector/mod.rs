//! OpenSearch vector projection over the `020` engine (`T129`–`T140`;
//! `FR-OS-801`…`FR-OS-816`).
//!
//! This module is a **projection**, never a second vector engine. A
//! `knn_vector`/`dense_vector` field is stored in its own `VECTOR` segment
//! section ([`crate::seg::VectorColumn`]) and mirrored into a
//! [`spacestorage_vector::VectorEngine`] collection whose point id is the
//! document `_id`. ANN, quantization and the HNSW graph all come from `020`;
//! this layer only maps the dialect onto it and projects the metric-native
//! score onto the documented `[0, 1]`, larger-is-better value
//! ([`score::project`]).
//!
//! ```text
//! mapping body ──field.rs──▶ VectorFieldSpec ──index.rs──▶ VectorEngine collection
//! `knn` clause ──query.rs──▶ KnnClause ────────index.rs──▶ KnnResolutions
//!                                        └──exec.rs──▶ per-document score
//! ```

pub mod field;
pub mod filter;
pub mod hybrid;
pub mod index;
pub mod query;
pub mod score;

pub use field::{SpaceType, VectorFieldSpec, VectorMethod};
pub use index::{DocIndex, VectorProjection};
pub use query::{KnnClause, KnnResolutions, MAX_K};
