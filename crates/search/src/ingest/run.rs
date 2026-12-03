//! Running a pipeline on the write path (`T168`; `FR-OS-1106`,
//! `FR-OS-1108`, `FR-OS-314`).
//!
//! One executor serves `_index`, `_bulk`, `_reindex` and `_simulate`: the same
//! [`run_processors`] call produces the stored `_source`, so `_simulate` cannot
//! drift from real ingest (`FR-OS-1107`, `SC-004`).
//!
//! Pipeline precedence: `?pipeline=` wins over `index.default_pipeline`; after
//! that, `index.final_pipeline` runs once more unless it is the same pipeline.

use std::collections::BTreeMap;
use std::sync::Arc;

use serde_json::Value;

use crate::error::SearchError;
use crate::index::IndexEngine;

use super::pipeline::PipelineDefinition;
use super::processor::{run_processors, IngestContext, TraceEntry};

/// The result of running ingest over one document.
#[derive(Debug, Clone)]
pub struct IngestOutcome {
    /// The document the write path stores.
    pub source: Value,
    /// `date_index_name` rewrote the target index.
    pub index_override: Option<String>,
    /// A `drop` processor discarded the document.
    pub dropped: bool,
    /// Per-processor trace, populated for `_simulate` and for a failed ingest.
    pub trace: Vec<TraceEntry>,
    /// The pipelines actually applied, in order.
    pub applied: Vec<String>,
}

impl IngestOutcome {
    fn empty(source: Value) -> Self {
        Self {
            source,
            index_override: None,
            dropped: false,
            trace: Vec::new(),
            applied: Vec::new(),
        }
    }
}

impl IndexEngine {
    /// Read `index.{key}` from an index's stored settings body.
    fn index_pipeline_setting(&self, index: &str, key: &str) -> Option<String> {
        self.indices
            .read()
            .get(index)
            .and_then(|handle| {
                handle
                    .metadata
                    .read()
                    .settings_body
                    .get("index")
                    .and_then(|index| index.get(key))
                    .and_then(Value::as_str)
                    .map(str::to_string)
            })
            .filter(|name| !name.is_empty())
    }

    /// Run the ingest chain for `index`. `requested` is `?pipeline=`.
    pub async fn run_ingest(
        &self,
        index: &str,
        source: &Value,
        requested: Option<&str>,
    ) -> Result<IngestOutcome, SearchError> {
        let default = self.index_pipeline_setting(index, "default_pipeline");
        let primary = requested
            .filter(|name| !name.is_empty())
            .map(str::to_string)
            .or(default);
        let final_pipeline = self.index_pipeline_setting(index, "final_pipeline");
        let Some(primary) = primary else {
            if let Some(final_pipeline) = final_pipeline {
                return self.run_ingest_chain(source, &[], Some(&final_pipeline));
            }
            return Ok(IngestOutcome::empty(source.clone()));
        };
        let mut extra = Vec::new();
        if let Some(final_pipeline) = final_pipeline {
            if final_pipeline != primary {
                extra.push(final_pipeline);
            }
        }
        self.run_ingest_chain(source, &[primary], extra.first().map(String::as_str))
    }

    /// Run one named pipeline: managed by the handler for `_simulate`, by the
    /// write path for ingest, and by a `pipeline` processor for nesting.
    pub fn run_ingest_named(
        &self,
        pipeline: &str,
        source: &Value,
    ) -> Result<IngestOutcome, SearchError> {
        self.run_ingest_chain(source, &[pipeline.to_string()], None)
    }

    /// Run `first` then `final_pipeline` over `source` with one registry
    /// snapshot, so a concurrent `PUT` cannot change the chain mid-request.
    fn run_ingest_chain(
        &self,
        source: &Value,
        first: &[String],
        final_pipeline: Option<&str>,
    ) -> Result<IngestOutcome, SearchError> {
        let registry = self.pipeline_snapshot();
        let mut context = IngestContext::new(source.clone());
        context.pipelines = Some(registry.clone());
        let mut outcome = IngestOutcome::empty(source.clone());
        for name in first {
            apply_pipeline(&registry, name, &mut context, &mut outcome)?;
        }
        if let Some(name) = final_pipeline {
            apply_pipeline(&registry, name, &mut context, &mut outcome)?;
        }
        outcome.source = context.source;
        outcome.index_override = context.index_override;
        outcome.dropped = context.dropped;
        Ok(outcome)
    }

    /// `_simulate` over an inline definition; see [`super::simulate`].
    pub(crate) fn run_inline_pipeline(
        &self,
        definition: &PipelineDefinition,
        source: &Value,
    ) -> Result<IngestOutcome, SearchError> {
        let registry = self.pipeline_snapshot();
        let mut registry = (*registry).clone();
        // An inline pipeline may not shadow a stored one of the same id.
        let name = definition.name.clone();
        registry.insert(name.clone(), Arc::new(definition.clone()));
        let mut context = IngestContext::new(source.clone());
        context.pipelines = Some(Arc::new(registry));
        let mut outcome = IngestOutcome::empty(source.clone());
        let registry = context.pipelines.clone().expect("set above");
        apply_pipeline(&registry, &name, &mut context, &mut outcome)?;
        outcome.source = context.source;
        outcome.index_override = context.index_override;
        outcome.dropped = context.dropped;
        Ok(outcome)
    }
}

fn apply_pipeline(
    registry: &BTreeMap<String, Arc<PipelineDefinition>>,
    name: &str,
    context: &mut IngestContext,
    outcome: &mut IngestOutcome,
) -> Result<(), SearchError> {
    let definition = registry.get(name).cloned().ok_or_else(|| {
        SearchError::IllegalArgument {
            reason: format!("pipeline [{name}] does not exist"),
        }
    })?;
    outcome.applied.push(name.to_string());
    match run_processors(&definition.processors, context, Some(&mut outcome.trace)) {
        Ok(()) => Ok(()),
        Err(_error) if !definition.on_failure.is_empty() => {
            run_processors(&definition.on_failure, context, Some(&mut outcome.trace))?;
            Ok(())
        }
        Err(error) => Err(error),
    }
}
