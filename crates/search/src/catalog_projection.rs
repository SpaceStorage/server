//! Catalog metadata projection for the deferred search engine (`030` FR-020).
//!
//! A production daemon catalog refuses synchronous [`ContainerCatalog::put`] and
//! [`ContainerCatalog::delete_row`]. Search metadata rows are a local projection
//! over engine-owned durable state (shard store, segment files), so they install
//! through [`ContainerCatalog::put_committed`] instead.

use spacestorage_types::{ContainerCatalog, TypeError};
use uuid::Uuid;

pub fn put_row(
    catalog: &mut ContainerCatalog,
    container: Uuid,
    key: &str,
    bytes: Vec<u8>,
) -> Result<(), TypeError> {
    catalog.put_committed(container, key.as_bytes(), &bytes, false)
}

pub fn delete_row(
    catalog: &mut ContainerCatalog,
    container: Uuid,
    key: &str,
) -> Result<bool, TypeError> {
    let present = catalog
        .get(container, key)?
        .is_some();
    if !present {
        return Ok(false);
    }
    catalog.put_committed(container, key.as_bytes(), &[], true)?;
    Ok(true)
}