//! The `IndexEngine` time-series search entry point (`T147`; `FR-OS-904`/
//! `FR-OS-909`).
//!
//! `_search` on a TSDS index with an aggregation takes this path: the body is
//! parsed once, projected onto the native `021` engine and rendered as the
//! documented `date_histogram` envelope. A non-TSDS index keeps the ordinary
//! lexical path unchanged.

use serde_json::Value;

use crate::error::SearchError;
use crate::index::IndexEngine;

use super::{dsl, tsds::TsdsDescriptor};

impl IndexEngine {
    /// Whether an index declares `index.mode: time_series`.
    pub fn is_time_series(&self, index: &str) -> Result<bool, SearchError> {
        let handle = self.index(index)?;
        Ok(TsdsDescriptor::from_metadata(&handle.metadata())?.is_some())
    }

    /// `_search` on a TSDS index: a `date_histogram` projection over `021`.
    pub async fn search_time_series(
        &self,
        index: &str,
        body: &Value,
    ) -> Result<Value, SearchError> {
        let handle = self.index(index)?;
        Self::ensure_open(&handle)?;
        let metadata = handle.metadata();
        let plan = dsl::parse(body, &metadata)?;
        dsl::execute(&handle, &metadata, &plan).await
    }
}
