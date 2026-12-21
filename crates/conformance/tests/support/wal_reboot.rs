//! Shared boot / reboot helpers for WAL kill→reboot client-content gates.
//!
//! Mirrors the Redis residual pattern: a real `LabNode` with durable storage
//! hooks, clean shutdown, then reopen of the same on-disk config and data dir
//! (`spacestorage_conformance::reboot_lab`).

use std::path::Path;

use spacestorage_conformance::{LabNode, boot_one_node, reboot_lab};
use spacestorage_types::{
    ContainerDefinition, ContainerDefinitionRecord, ContainerSchema, Field, StorageModeChoice,
    ValueDomain,
};

/// Boot the first-binary one-node lab and require storage hooks (WAL) to be open.
pub async fn boot_with_storage(root: &Path) -> LabNode {
    let lab = boot_one_node(root).await;
    assert!(
        lab.node.storage.read().await.is_some(),
        "storage engine must be open for WAL durability"
    );
    lab
}

/// Create a container through the node's committed definition path (`030` T039).
///
/// After phase 3 a local catalog/cache definition is not authority, so WAL
/// reboot tests must establish the container in committed cluster metadata.
pub async fn commit_container(lab: &LabNode, namespace: &str, name: &str, type_name: &str) {
    commit_container_with_mode(lab, namespace, name, type_name, StorageModeChoice::Persistent).await;
}

pub async fn commit_container_with_mode(
    lab: &LabNode,
    namespace: &str,
    name: &str,
    type_name: &str,
    mode: StorageModeChoice,
) {
    let service = {
        let guard = lab.node.commit.read().expect("commit slot");
        guard
            .as_ref()
            .cloned()
            .expect("the complete-product node installs a commit service")
    };
    let schema = match type_name {
        "relational_table" => Some(ContainerSchema {
            fields: vec![
                Field {
                    name: "id".into(),
                    domain: ValueDomain::Utf8,
                    nullable: false,
                },
                Field {
                    name: "v".into(),
                    domain: ValueDomain::Utf8,
                    nullable: true,
                },
            ],
        }),
        "search_index" => Some(ContainerSchema {
            fields: vec![Field {
                name: "_id".into(),
                domain: ValueDomain::Utf8,
                nullable: false,
            }],
        }),
        _ => None,
    };
    let definition = ContainerDefinition {
        type_name: type_name.into(),
        mode,
        multi_active: false,
        schema,
        encryption: None,
    };
    let record = ContainerDefinitionRecord::new(
        namespace,
        name,
        spacestorage_types::container_id_for(namespace, name),
        definition,
        "lab",
    );
    service
        .create_container(record)
        .await
        .unwrap_or_else(|error| panic!("commit container {namespace}/{name}: {error}"));
}

/// Shut down `lab` and boot again from the same conf + data directory.
///
/// Asserts storage hooks reattach after reopen so subsequent protocol reads
/// exercise the durable catalog path, not a fresh memory-only catalog.
pub async fn reboot_with_storage(lab: LabNode) -> LabNode {
    let lab = reboot_lab(lab).await;
    assert!(
        lab.node.storage.read().await.is_some(),
        "storage engine must reopen after kill→reboot"
    );
    lab
}
