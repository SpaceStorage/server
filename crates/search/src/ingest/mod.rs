//! Ingest pipelines: processors, pipeline CRUD, execution and `_simulate`.
//!
//! A pipeline is an ordered list of processors that mutate a document before it
//! is stored. The same executor drives real ingest (`_index`, `_bulk`,
//! `_reindex`) and `_simulate`, so `_simulate` reports exactly what ingest will
//! store (FR-1101..FR-1110).
//!
//! Refused by name (not silently ignored): external processors that need a
//! network or a geolocation database (`enrich`, `geoip`, `user_agent`), the
//! `pipeline` processor when it would recurse or name an unknown pipeline, and
//! the `script` processor when the script is not a bounded expression.

pub mod pipeline;
pub mod processor;
pub mod run;
pub mod simulate;
