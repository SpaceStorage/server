//! `_simulate` (`T169`; `FR-OS-1107`, `SC-004`).
//!
//! Simulation calls the same [`IndexEngine::run_inline_pipeline`] /
//! [`IndexEngine::run_ingest_named`] the write path calls, so for the same input
//! the simulated `_source` is byte-identical to what ingest stores. Nothing is
//! written: the shard, the mapping and the sequence numbers are untouched.

use serde_json::{json, Value};

use crate::error::SearchError;
use crate::index::IndexEngine;

use super::pipeline::PipelineDefinition;
use super::run::IngestOutcome;

impl IndexEngine {
    /// `POST /_ingest/pipeline/_simulate` — an inline pipeline body.
    pub fn simulate_inline_pipeline(
        &self,
        pipeline: &Value,
        docs: &Value,
        verbose: bool,
    ) -> Result<Value, SearchError> {
        let definition =
            PipelineDefinition::from_json("simulate-inline", pipeline)?;
        self.simulate_with(|source| self.run_inline_pipeline(&definition, source), docs, verbose)
    }

    /// `POST /_ingest/pipeline/{id}/_simulate` — a stored pipeline.
    pub fn simulate_stored_pipeline(
        &self,
        name: &str,
        docs: &Value,
        verbose: bool,
    ) -> Result<Value, SearchError> {
        if self.get_pipeline(name).is_none() {
            return Err(SearchError::IllegalArgument {
                reason: format!("pipeline [{name}] does not exist"),
            });
        }
        self.simulate_with(|source| self.run_ingest_named(name, source), docs, verbose)
    }

    fn simulate_with(
        &self,
        run: impl Fn(&Value) -> Result<IngestOutcome, SearchError>,
        docs: &Value,
        verbose: bool,
    ) -> Result<Value, SearchError> {
        let docs = docs
            .as_array()
            .ok_or_else(|| SearchError::IllegalArgument {
                reason: "[docs] must be an array of {_source} objects".into(),
            })?;
        let mut results = Vec::with_capacity(docs.len());
        for entry in docs {
            let object = entry.as_object().ok_or_else(|| SearchError::IllegalArgument {
                reason: "each simulate document must be an object".into(),
            })?;
            let index = object.get("_index").and_then(Value::as_str).unwrap_or("_simulate");
            let id = object.get("_id").and_then(Value::as_str).unwrap_or("_id");
            let source = object.get("_source").cloned().ok_or_else(|| {
                SearchError::IllegalArgument {
                    reason: "each simulate document must carry [_source]".into(),
                }
            })?;
            let doc = match run(&source) {
                Ok(outcome) => {
                    let mut doc = json!({
                        "_index": index,
                        "_id": id,
                        "_source": outcome.source,
                    });
                    if outcome.dropped {
                        doc.as_object_mut()
                            .expect("object")
                            .insert("dropped".into(), json!(true));
                    }
                    if let Some(target) = outcome.index_override {
                        doc.as_object_mut()
                            .expect("object")
                            .insert("_index_override".into(), json!(target));
                    }
                    if verbose {
                        doc.as_object_mut().expect("object").insert(
                            "processor_results".into(),
                            Value::Array(
                                outcome.trace.iter().map(|entry| entry.to_json()).collect(),
                            ),
                        );
                    }
                    doc
                }
                Err(error) => json!({
                    "_index": index,
                    "_id": id,
                    "error": {
                        "type": error.code(),
                        "reason": error.to_string(),
                    },
                }),
            };
            results.push(json!({ "doc": doc }));
        }
        Ok(json!({ "docs": results }))
    }
}
