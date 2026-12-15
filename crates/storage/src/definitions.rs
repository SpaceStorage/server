//! Persist container definitions for boot restore (`{data_dir}/catalog/definitions.jsonl`).
//!
//! `030` T040: each line is written from the full committed
//! [`ContainerDefinitionRecord`]. The file is a fast-start cache only: the
//! cluster state is authoritative and a line present only in this file never
//! creates a container (FR-012).

use crate::error::StorageError;
use crate::mode::StorageMode;
use serde_json::json;
use spacestorage_types::{
    ContainerDefinition, ContainerDefinitionRecord, ContainerSchema, EncryptionDeclaration,
    L3Model, StorageModeChoice,
};
use std::path::{Path, PathBuf};
use uuid::Uuid;

#[derive(Debug, Clone)]
pub struct PersistedDefinition {
    pub id: Uuid,
    pub namespace: String,
    pub name: String,
    pub model: L3Model,
    pub mode: StorageMode,
    pub type_name: String,
    pub schema: Option<ContainerSchema>,
    pub multi_active: bool,
    pub encryption: Option<EncryptionDeclaration>,
    pub quorum_domain: String,
}

impl From<&ContainerDefinitionRecord> for PersistedDefinition {
    fn from(record: &ContainerDefinitionRecord) -> Self {
        let model = record.model().unwrap_or(L3Model::KvStore);
        Self {
            id: record.container_id,
            namespace: record.namespace.clone(),
            name: record.name.clone(),
            model,
            mode: storage_mode(record.definition.mode),
            type_name: record.type_name.clone(),
            schema: record.definition.schema.clone(),
            multi_active: record.definition.multi_active,
            encryption: record.definition.encryption.clone(),
            quorum_domain: record.quorum_domain.clone(),
        }
    }
}

impl PersistedDefinition {
    /// Convert the cache row back into the full committed record shape.
    pub fn to_record(&self) -> ContainerDefinitionRecord {
        ContainerDefinitionRecord {
            namespace: self.namespace.clone(),
            name: self.name.clone(),
            container_id: self.id,
            type_name: self.type_name.clone(),
            definition: ContainerDefinition {
                type_name: self.type_name.clone(),
                mode: mode_choice(self.mode),
                multi_active: self.multi_active,
                schema: self.schema.clone(),
                encryption: self.encryption.clone(),
            },
            quorum_domain: self.quorum_domain.clone(),
        }
    }
}

fn storage_mode(mode: StorageModeChoice) -> StorageMode {
    match mode {
        StorageModeChoice::Memory => StorageMode::Memory,
        StorageModeChoice::Persistent => StorageMode::Persistent,
        StorageModeChoice::Hybrid => StorageMode::Hybrid,
    }
}

fn mode_choice(mode: StorageMode) -> StorageModeChoice {
    match mode {
        StorageMode::Memory => StorageModeChoice::Memory,
        StorageMode::Persistent => StorageModeChoice::Persistent,
        StorageMode::Hybrid => StorageModeChoice::Hybrid,
    }
}

fn path(data_dir: &Path) -> PathBuf {
    data_dir.join("catalog").join("definitions.jsonl")
}

pub async fn append_definition(
    data_dir: &Path,
    def: &PersistedDefinition,
) -> Result<(), StorageError> {
    let p = path(data_dir);
    let line = definition_line(def);
    let p2 = p.clone();
    let line2 = line.clone();
    tokio::task::spawn_blocking(move || {
        if let Some(parent) = p2.parent() {
            std::fs::create_dir_all(parent)?;
        }
        use std::io::Write;
        let mut f = std::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(&p2)?;
        f.write_all(line2.as_bytes())?;
        f.sync_all()?;
        Ok::<(), std::io::Error>(())
    })
    .await
    .map_err(|e| StorageError::Join(e.to_string()))?
    .map_err(StorageError::Io)?;
    Ok(())
}

/// Blocking twin of [`append_definition`] for the sync durable hook (`013`).
///
/// Appends the JSONL line and fsyncs on the calling (blocking) thread with no
/// runtime timer or `Handle::block_on` bridging.
pub fn append_definition_blocking(
    data_dir: &Path,
    def: &PersistedDefinition,
) -> Result<(), StorageError> {
    let p = path(data_dir);
    if let Some(parent) = p.parent() {
        std::fs::create_dir_all(parent)?;
    }
    use std::io::Write;
    let mut f = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(&p)?;
    f.write_all(definition_line(def).as_bytes())?;
    f.sync_all()?;
    Ok(())
}

fn definition_line(def: &PersistedDefinition) -> String {
    let record = def.to_record();
    format!(
        "{}\n",
        json!({
            "id": def.id.to_string(),
            "namespace": def.namespace,
            "name": def.name,
            "model": def.model.machine_name(),
            "mode": match def.mode {
                StorageMode::Memory => "memory",
                StorageMode::Persistent => "persistent",
                StorageMode::Hybrid => "hybrid",
            },
            "type_name": def.type_name,
            "schema": def.schema,
            "multi_active": def.multi_active,
            "encryption": def.encryption,
            "key_ref": def.encryption.as_ref().map(|enc| enc.key_ref.clone()),
            "quorum_domain": def.quorum_domain,
            "definition": record.definition,
        })
    )
}

fn parse_mode(value: Option<&serde_json::Value>, fallback: StorageMode) -> StorageMode {
    match value.and_then(|x| x.as_str()).unwrap_or("") {
        "memory" | "Memory" => StorageMode::Memory,
        "hybrid" | "Hybrid" => StorageMode::Hybrid,
        "persistent" | "Persistent" => StorageMode::Persistent,
        _ => fallback,
    }
}

pub async fn load_definitions(data_dir: &Path) -> Result<Vec<PersistedDefinition>, StorageError> {
    let p = path(data_dir);
    let p2 = p.clone();
    let bytes = tokio::task::spawn_blocking(move || {
        if !p2.exists() {
            return Ok::<Option<Vec<u8>>, std::io::Error>(None);
        }
        Ok(Some(std::fs::read(&p2)?))
    })
    .await
    .map_err(|e| StorageError::Join(e.to_string()))??;
    let Some(bytes) = bytes else {
        return Ok(Vec::new());
    };
    let text = String::from_utf8_lossy(&bytes);
    let mut out = Vec::new();
    for line in text.lines() {
        let line = line.trim();
        if line.is_empty() {
            continue;
        }
        let v: serde_json::Value = serde_json::from_str(line)
            .map_err(|e| StorageError::WalCorrupt(format!("catalog parse: {e}")))?;
        let id = v
            .get("id")
            .or_else(|| v.get("container_id"))
            .and_then(|x| x.as_str())
            .ok_or_else(|| StorageError::WalCorrupt("catalog missing id".into()))?;
        let container_id = Uuid::parse_str(id)
            .map_err(|e| StorageError::WalCorrupt(format!("catalog uuid: {e}")))?;
        let definition = v.get("definition").cloned();
        let mode = parse_mode(
            v.get("mode")
                .or_else(|| definition.as_ref().and_then(|d| d.get("mode"))),
            StorageMode::Persistent,
        );
        let model = v
            .get("model")
            .and_then(|x| x.as_str())
            .or_else(|| {
                v.get("type_name").and_then(|x| x.as_str()).or_else(|| {
                    definition
                        .as_ref()
                        .and_then(|d| d.get("type_name"))
                        .and_then(|x| x.as_str())
                })
            })
            .and_then(L3Model::parse)
            .unwrap_or(L3Model::KvStore);
        let type_name = v
            .get("type_name")
            .and_then(|x| x.as_str())
            .or_else(|| {
                definition
                    .as_ref()
                    .and_then(|d| d.get("type_name"))
                    .and_then(|x| x.as_str())
            })
            .unwrap_or_else(|| model.machine_name())
            .to_string();
        let schema = v
            .get("schema")
            .or_else(|| definition.as_ref().and_then(|d| d.get("schema")))
            .and_then(|s| serde_json::from_value::<ContainerSchema>(s.clone()).ok());
        let multi_active = v
            .get("multi_active")
            .or_else(|| definition.as_ref().and_then(|d| d.get("multi_active")))
            .and_then(|x| x.as_bool())
            .unwrap_or(false);
        let encryption = v
            .get("encryption")
            .or_else(|| definition.as_ref().and_then(|d| d.get("encryption")))
            .and_then(|e| serde_json::from_value::<EncryptionDeclaration>(e.clone()).ok());
        let quorum_domain = v
            .get("quorum_domain")
            .and_then(|x| x.as_str())
            .unwrap_or("default")
            .to_string();
        out.push(PersistedDefinition {
            id: container_id,
            namespace: v
                .get("namespace")
                .and_then(|x| x.as_str())
                .unwrap_or("demo")
                .into(),
            name: v
                .get("name")
                .and_then(|x| x.as_str())
                .unwrap_or("data")
                .into(),
            model,
            mode,
            type_name,
            schema,
            multi_active,
            encryption,
            quorum_domain,
        });
    }
    Ok(out)
}
