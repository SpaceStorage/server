use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum StorageModeChoice {
    Memory,
    Persistent,
    Hybrid,
}

impl Default for StorageModeChoice {
    fn default() -> Self {
        Self::Persistent
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum EncryptionAlgorithm {
    Aes256Gcm,
    ChaCha20Poly1305,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum EncryptionScope {
    Drives,
    DrivesAndMemory,
}

/// Container metadata contains a key reference only; there is deliberately no key-bytes field.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct EncryptionDeclaration {
    pub algorithm: EncryptionAlgorithm,
    pub key_ref: String,
    pub scope: EncryptionScope,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ContainerDefinition {
    pub type_name: String,
    pub mode: StorageModeChoice,
    pub multi_active: bool,
    pub schema: Option<crate::schema::ContainerSchema>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub encryption: Option<EncryptionDeclaration>,
}

/// A container definition as committed cluster metadata (030 phase 3 stores it
/// in `ClusterState.containers`; the commit and control-plane DTOs reference it
/// from phase 0).
///
/// It embeds the existing [`ContainerDefinition`] verbatim rather than restating
/// it: `mode`, `multi_active`, `schema` and `encryption` live only in
/// `definition`, so the two can never drift, and `ContainerDefinition`'s own
/// encoding is unchanged.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ContainerDefinitionRecord {
    pub namespace: String,
    pub name: String,
    pub container_id: crate::ident::ContainerId,
    /// The declared type name (`kv_store`, `relational_table`, …), resolved to a
    /// model with [`crate::L3Model::parse`].
    pub type_name: String,
    /// The definition exactly as created.
    pub definition: ContainerDefinition,
    /// The source domain every level counts in.
    pub quorum_domain: String,
}

impl ContainerDefinitionRecord {
    pub fn new(
        namespace: impl Into<String>,
        name: impl Into<String>,
        container_id: crate::ident::ContainerId,
        definition: ContainerDefinition,
        quorum_domain: impl Into<String>,
    ) -> Self {
        Self {
            namespace: namespace.into(),
            name: name.into(),
            container_id,
            type_name: definition.type_name.clone(),
            definition,
            quorum_domain: quorum_domain.into(),
        }
    }

    /// The storage mode, read from the embedded definition.
    pub fn mode(&self) -> StorageModeChoice {
        self.definition.mode
    }

    pub fn multi_active(&self) -> bool {
        self.definition.multi_active
    }

    pub fn schema(&self) -> Option<&crate::schema::ContainerSchema> {
        self.definition.schema.as_ref()
    }

    pub fn encryption(&self) -> Option<&EncryptionDeclaration> {
        self.definition.encryption.as_ref()
    }

    /// The L3 model the declared type name resolves to, if any.
    pub fn model(&self) -> Option<crate::L3Model> {
        crate::L3Model::parse(&self.type_name)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ident::container_id_for;

    fn definition() -> ContainerDefinition {
        ContainerDefinition {
            type_name: "kv_store".into(),
            mode: StorageModeChoice::Persistent,
            multi_active: false,
            schema: None,
            encryption: None,
        }
    }

    #[test]
    fn container_definition_record_round_trips_through_serde() {
        let record = ContainerDefinitionRecord::new(
            "demo",
            "kv",
            container_id_for("demo", "kv"),
            definition(),
            "lab",
        );
        let json = serde_json::to_string(&record).expect("serialize");
        let back: ContainerDefinitionRecord = serde_json::from_str(&json).expect("deserialize");
        // Byte-equal after a round-trip: the record is compared through its
        // encoding, which is what the cluster log stores.
        assert_eq!(
            serde_json::to_value(&back).expect("re-serialize"),
            serde_json::to_value(&record).expect("serialize")
        );
        assert_eq!(back.namespace, "demo");
        assert_eq!(back.name, "kv");
        assert_eq!(back.container_id, container_id_for("demo", "kv"));
        assert_eq!(back.quorum_domain, "lab");
        assert_eq!(back.definition.type_name, "kv_store");
        assert_eq!(back.type_name, "kv_store");
        assert_eq!(back.type_name, "kv_store");
        assert_eq!(back.model(), Some(crate::L3Model::KvStore));
        assert_eq!(back.mode(), StorageModeChoice::Persistent);
        assert!(!back.multi_active());
    }

    #[test]
    fn the_record_embeds_the_definition_instead_of_restating_it() {
        let mut definition = definition();
        definition.mode = StorageModeChoice::Memory;
        definition.multi_active = false;
        let record = ContainerDefinitionRecord::new(
            "demo",
            "kv",
            container_id_for("demo", "kv"),
            definition.clone(),
            "lab",
        );
        let value = serde_json::to_value(&record).expect("serialize");
        let object = value.as_object().expect("record object");
        // `mode`/`schema`/`multi_active`/`encryption` exist only under `definition`.
        assert!(!object.contains_key("mode"));
        assert!(!object.contains_key("schema"));
        assert!(!object.contains_key("multi_active"));
        assert!(!object.contains_key("encryption"));
        assert_eq!(
            object
                .get("definition")
                .expect("embedded definition")
                .as_object()
                .expect("definition object")
                .get("mode"),
            Some(&serde_json::json!("Memory"))
        );
    }

    /// `ContainerDefinition`'s own encoding is unchanged by this record's
    /// arrival: no new key, no renamed key.
    #[test]
    fn container_definition_encoding_is_unchanged() {
        let value = serde_json::to_value(definition()).expect("serialize");
        assert_eq!(
            value,
            serde_json::json!({
                "type_name": "kv_store",
                "mode": "Persistent",
                "multi_active": false,
                "schema": null,
            })
        );
    }
}
