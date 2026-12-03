//! `_close` / `_open` (`T105`; FR-OS-212/213).
//!
//! Closing marks the index state and every shard manifest `Closed`, so a read
//! or write is refused with `index_closed_exception` while `GET /{index}`
//! keeps returning the metadata. Opening restores the manifest state and
//! republishes the recovered generation, so searches see the same documents
//! that were visible before the close.

use serde_json::{json, Map, Value};

use crate::error::SearchError;
use crate::store::ShardManifestState;

use super::metadata::save_row;
use super::{IndexEngine, IndexState};

impl IndexEngine {
    /// `POST /{index}/_close`.
    pub fn close_index(&self, names: &[String]) -> Result<Value, SearchError> {
        let mut indices = Map::new();
        for name in names {
            let handle = self.index(name)?;
            if handle.metadata().state == IndexState::Closed {
                indices.insert(name.clone(), json!({ "closed": true }));
                continue;
            }
            for entry in handle.shard_table() {
                entry
                    .store
                    .set_manifest_state(ShardManifestState::Closed)
                    .map_err(super::store_error)?;
            }
            let mut metadata = handle.metadata();
            metadata.state = IndexState::Closed;
            metadata.generation = metadata.generation.saturating_add(1);
            save_row(self, metadata.uuid, &metadata)?;
            *handle.metadata.write() = metadata;
            indices.insert(name.clone(), json!({ "closed": true }));
        }
        Ok(json!({
            "acknowledged": true,
            "shards_acknowledged": true,
            "indices": indices,
        }))
    }

    /// `POST /{index}/_open`.
    pub async fn open_index(&self, names: &[String]) -> Result<Value, SearchError> {
        let mut indices = Map::new();
        for name in names {
            let handle = self.index(name)?;
            let mut metadata = handle.metadata();
            if metadata.state == IndexState::Closed {
                for entry in handle.shard_table() {
                    entry
                        .store
                        .set_manifest_state(ShardManifestState::Active)
                        .map_err(super::store_error)?;
                }
                metadata.state = IndexState::Open;
                metadata.generation = metadata.generation.saturating_add(1);
                save_row(self, metadata.uuid, &metadata)?;
                *handle.metadata.write() = metadata;
                // Republish the recovered table so the searcher generation is
                // live again, exactly as after a restart.
                super::refresh::refresh(self, &handle).await?;
            }
            indices.insert(name.clone(), json!({ "opened": true }));
        }
        Ok(json!({
            "acknowledged": true,
            "shards_acknowledged": true,
            "indices": indices,
        }))
    }
}
