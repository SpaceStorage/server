//! MongoDB rename inventory policy (`031` INV-004).

/// Mirrors `spacestorage_config::model::RenameInventoryMode` (no config crate dep).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Default)]
pub enum RenameInventoryMode {
    #[default]
    Committed,
    LocalCatalog,
}

#[derive(Clone, Copy, Debug, Default)]
pub struct RenamePolicy {
    pub mode: RenameInventoryMode,
    pub production_profile: bool,
}

impl RenamePolicy {
    /// `true` → replica-visible inventory via commit path; `false` → lab local catalog only.
    pub fn use_committed_inventory(&self) -> Result<bool, &'static str> {
        if self.production_profile && self.mode == RenameInventoryMode::LocalCatalog {
            return Err("rename_inventory_local_catalog_refused_in_production");
        }
        Ok(matches!(self.mode, RenameInventoryMode::Committed))
    }

    /// INV-004: production rename must never fall back to the node-local
    /// catalog when replica-visible inventory is unavailable. Labs may keep the
    /// historical local snapshot when the commit service has no committed
    /// container record yet.
    pub fn allow_local_catalog_fallback(&self) -> bool {
        !self.production_profile
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn local_catalog_refused_when_production_profile() {
        let policy = RenamePolicy {
            mode: RenameInventoryMode::LocalCatalog,
            production_profile: true,
        };
        assert_eq!(
            policy.use_committed_inventory(),
            Err("rename_inventory_local_catalog_refused_in_production")
        );
    }

    #[test]
    fn local_catalog_allowed_in_lab() {
        let policy = RenamePolicy {
            mode: RenameInventoryMode::LocalCatalog,
            production_profile: false,
        };
        assert_eq!(policy.use_committed_inventory(), Ok(false));
    }

    #[test]
    fn local_catalog_fallback_refused_in_production() {
        let policy = RenamePolicy {
            mode: RenameInventoryMode::Committed,
            production_profile: true,
        };
        assert!(!policy.allow_local_catalog_fallback());
    }

    #[test]
    fn local_catalog_fallback_allowed_in_lab() {
        let policy = RenamePolicy {
            mode: RenameInventoryMode::Committed,
            production_profile: false,
        };
        assert!(policy.allow_local_catalog_fallback());
    }
}