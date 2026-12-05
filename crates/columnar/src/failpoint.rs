//! One-shot crash-injection seam (`025` T068, T073).
//!
//! The seam exists so `ch_core_durability` can stop a child process at a
//! named crash seam (`contracts/manifest-and-recovery.md` §6, S0–S14). It is
//! compiled into test builds and into builds with the `ch-failpoints` feature;
//! a production build without that feature compiles [`hit`] to a constant
//! `false` and carries no environment check on the hot path.

/// Whether the failpoint hook is compiled in. A release build without
/// `ch-failpoints` (and outside `cfg(test)`) reports `false`.
pub const FAILPOINT_HOOKS_ENABLED: bool = cfg!(any(test, feature = "ch-failpoints"));

/// Stable names for the crash seams a subprocess test can stop at.
pub mod site {
    pub const S0_PARSE: &str = "s0_parse";
    pub const S1_APPEND: &str = "s1_append";
    pub const S2_PARTIAL_FLUSH: &str = "s2_partial_flush";
    pub const S3_AFTER_FLUSH_BEFORE_DURABLE: &str = "s3_after_flush_before_durable";
    pub const S4_AFTER_ACK_BEFORE_MEMTABLE: &str = "s4_after_ack_before_memtable";
    pub const S5_PART_WRITE: &str = "s5_part_write";
    pub const S6_PART_FSYNC_BEFORE_MANIFEST: &str = "s6_part_fsync_before_manifest";
    pub const S7_MANIFEST_RENAME: &str = "s7_manifest_rename";
    pub const S8_MANIFEST_SWAP_BEFORE_MEMTABLE_DROP: &str = "s8_manifest_swap_before_memtable_drop";
    pub const S9_MERGE_OUTPUT_WRITE: &str = "s9_merge_output_write";
    pub const S10_MERGE_FSYNC_BEFORE_COMMIT: &str = "s10_merge_fsync_before_commit";
    pub const S11_AFTER_COMMIT_BEFORE_PUBLISH: &str = "s11_after_commit_before_publish";
    pub const S12_AFTER_PUBLISH_BEFORE_INPUT_DELETE: &str = "s12_after_publish_before_input_delete";
    pub const S13_CREATE_BEFORE_CATALOG: &str = "s13_create_before_catalog";
    pub const S14_DROP_BEFORE_CATALOG: &str = "s14_drop_before_catalog";
}

#[cfg(any(test, feature = "ch-failpoints"))]
mod hooks {
    use std::collections::BTreeSet;
    use std::sync::{Mutex, OnceLock};

    fn fired() -> &'static Mutex<BTreeSet<String>> {
        static FIRED: OnceLock<Mutex<BTreeSet<String>>> = OnceLock::new();
        FIRED.get_or_init(|| Mutex::new(BTreeSet::new()))
    }

    /// In-process override for tests that must not race on the environment
    /// variable (`T233`). Thread-local, so a parallel test on another worker
    /// never observes it; the `#[tokio::test]` current-thread runtime keeps the
    /// async task on the thread that set it.
    #[cfg(test)]
    thread_local! {
        static OVERRIDDEN: std::cell::RefCell<Option<String>> =
            const { std::cell::RefCell::new(None) };
    }

    #[cfg(test)]
    pub fn set(site: &str) {
        OVERRIDDEN.with(|slot| *slot.borrow_mut() = Some(site.to_string()));
        fired().lock().unwrap().clear();
    }

    #[cfg(test)]
    pub fn clear() {
        OVERRIDDEN.with(|slot| *slot.borrow_mut() = None);
        fired().lock().unwrap().clear();
    }

    /// True exactly once for the site named by `SPACESTORAGE_TEST_FAILPOINT`.
    ///
    /// The process crashes (the caller decides how) only on the first hit, so a
    /// restart cannot loop forever at the same seam.
    pub fn hit(site: &str) -> bool {
        #[cfg(test)]
        let wanted = OVERRIDDEN
            .with(|slot| slot.borrow().clone())
            .or_else(|| std::env::var("SPACESTORAGE_TEST_FAILPOINT").ok());
        #[cfg(not(test))]
        let wanted = std::env::var("SPACESTORAGE_TEST_FAILPOINT").ok();
        let Some(wanted) = wanted else {
            return false;
        };
        if wanted != site {
            return false;
        }
        fired().lock().unwrap().insert(site.to_string())
    }

    /// Test-only: forget which sites have fired.
    pub fn reset() {
        fired().lock().unwrap().clear();
    }
}

/// True exactly once when `SPACESTORAGE_TEST_FAILPOINT` names `site`.
#[cfg(any(test, feature = "ch-failpoints"))]
pub fn hit(site: &str) -> bool {
    hooks::hit(site)
}

/// Production build without the feature: no environment read, no hook.
#[cfg(not(any(test, feature = "ch-failpoints")))]
#[inline(always)]
pub fn hit(_site: &str) -> bool {
    false
}

#[cfg(test)]
pub(crate) use hooks::reset as reset_for_test;

#[cfg(test)]
pub(crate) fn set_for_test(site: &str) {
    hooks::set(site);
}

#[cfg(test)]
pub(crate) fn clear_for_test() {
    hooks::clear();
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Mutex;

    /// These two tests mutate one process-wide environment variable, so they
    /// must not observe each other's mutation.
    static ENV_LOCK: Mutex<()> = Mutex::new(());

    fn clear_env() {
        // SAFETY: the tests serialize environment access with `ENV_LOCK`.
        unsafe { std::env::remove_var("SPACESTORAGE_TEST_FAILPOINT") };
    }

    /// T068: with no variable set the seam never fires.
    #[test]
    fn failpoint_is_inert_without_the_env_variable() {
        let _guard = ENV_LOCK.lock().unwrap();
        clear_for_test();
        clear_env();
        reset_for_test();
        assert!(!hit(site::S1_APPEND));
        assert!(!hit(site::S7_MANIFEST_RENAME));
    }

    /// T068: the named site fires once, then the registry remembers it fired.
    #[test]
    fn failpoint_fires_once_at_the_named_site() {
        let _guard = ENV_LOCK.lock().unwrap();
        clear_for_test();
        // SAFETY: the tests serialize environment access with `ENV_LOCK`.
        unsafe { std::env::set_var("SPACESTORAGE_TEST_FAILPOINT", site::S7_MANIFEST_RENAME) };
        reset_for_test();

        assert!(!hit(site::S5_PART_WRITE));
        assert!(hit(site::S7_MANIFEST_RENAME));
        assert!(!hit(site::S7_MANIFEST_RENAME));
        assert!(!hit(site::S7_MANIFEST_RENAME));

        clear_env();
        reset_for_test();
    }

    /// T068: the cfg split is the release assertion. A build with neither
    /// `cfg(test)` nor `ch-failpoints` compiles the no-op arm, so it carries no
    /// hook and cannot fire.
    #[test]
    fn release_build_without_ch_failpoints_has_no_hook() {
        assert_eq!(
            FAILPOINT_HOOKS_ENABLED,
            cfg!(any(test, feature = "ch-failpoints"))
        );
        #[cfg(any(test, feature = "ch-failpoints"))]
        assert!(FAILPOINT_HOOKS_ENABLED);
    }
}
