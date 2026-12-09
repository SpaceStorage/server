//! One-shot crash-injection seam (`025` T068, T073).
//!
//! The seam exists so `ch_core_durability` can stop a child process at a
//! named crash seam (`contracts/manifest-and-recovery.md` §6, S0–S14). It is
//! compiled into test builds and into builds with the `ch-failpoints` feature;
//! a production build without that feature compiles [`hit`] to a constant
//! `false` and carries no environment check on the hot path.
//!
//! Three variables are read, all inert unless set:
//!
//! - `SPACESTORAGE_TEST_FAILPOINT` names the site (unchanged).
//! - `SPACESTORAGE_TEST_FAILPOINT_ARM` names a path. When set, the seam stays
//!   inert until that path exists, so an **out-of-process** test can let the
//!   real `spacestoraged` acknowledge rows first and arm the seam afterwards —
//!   the same ordering the in-process child gets by setting the variable late.
//! - `SPACESTORAGE_TEST_FAILPOINT_CRASH` makes the first hit deliver `SIGKILL`
//!   to the process itself. That is the out-of-process equivalent of the child
//!   test calling `kill -9` at the seam: the crash lands exactly at the seam
//!   instead of at whatever point the parent happened to observe the error.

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
    /// `T258`: before a mutation part-completion (`MutationPart`) record.
    pub const S15_MUTATION_BEFORE_COMMIT: &str = "s15_mutation_before_commit";
    /// `T258`: after the completion record, before the manifest publish.
    pub const S16_MUTATION_AFTER_COMMIT_BEFORE_PUBLISH: &str =
        "s16_mutation_after_commit_before_publish";
    /// `T258`: after the manifest publish, before the input files are deleted.
    pub const S17_MUTATION_AFTER_PUBLISH_BEFORE_INPUT_DELETE: &str =
        "s17_mutation_after_publish_before_input_delete";
    /// `T171`: the replacement parts are written as orphans, before the durable
    /// `AlterSchema` record. A crash here leaves the old schema live; boot reaps
    /// the orphans.
    pub const S19_SCHEMA_BEFORE_PUBLISH: &str = "s19_schema_before_publish";
    /// `T171`: the durable `AlterSchema` record exists, before the atomic
    /// part-set swap. Boot must finish the prepared rewrite from the old schema.
    pub const S18_SCHEMA_AFTER_RECORD_BEFORE_REWRITE: &str =
        "s18_schema_after_record_before_rewrite";
    /// `T171`: the new part set and `schema_version` are live, before the
    /// catalog/runtime descriptor changes. Boot keeps the new schema.
    pub const S20_SCHEMA_AFTER_PUBLISH_BEFORE_CATALOG: &str =
        "s20_schema_after_publish_before_catalog";
    /// `T213` (W2 TTL): every replacement part of a TTL pass is written as an
    /// orphan, before the manifest publish. A crash here keeps the previous
    /// generation; boot reaps the orphans and every row is still visible.
    pub const S21_TTL_BEFORE_PUBLISH: &str = "s21_ttl_before_publish";
    /// `T213` (W4 transfer): the received part was renamed into its final
    /// immutable path, before the manifest publish. A crash here leaves an
    /// unreferenced part that boot reaps; nothing is half-published.
    pub const S22_TRANSFER_AFTER_RENAME_BEFORE_PUBLISH: &str =
        "s22_transfer_after_rename_before_publish";
    /// `T213` (W5 dictionary): a refresh published its new part set, before the
    /// durable status record. On boot the snapshot is rebuilt from the published
    /// parts, so `system.dictionaries.element_count` must describe the live
    /// snapshot, not the stale status.
    pub const S23_DICTIONARY_AFTER_PUBLISH_BEFORE_STATUS: &str =
        "s23_dictionary_after_publish_before_status";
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
        /// `T235`: the same thread-local treatment for the arm gate, so a unit
        /// test can prove the gate without mutating the process environment a
        /// parallel engine test would read.
        static ARMED_OVERRIDE: std::cell::Cell<Option<bool>> =
            const { std::cell::Cell::new(None) };
    }

    #[cfg(test)]
    pub fn set(site: &str) {
        OVERRIDDEN.with(|slot| *slot.borrow_mut() = Some(site.to_string()));
        fired().lock().unwrap().clear();
    }

    #[cfg(test)]
    pub fn clear() {
        OVERRIDDEN.with(|slot| *slot.borrow_mut() = None);
        ARMED_OVERRIDE.with(|slot| slot.set(None));
        fired().lock().unwrap().clear();
    }

    /// Test-only: override the arm gate on this thread.
    #[cfg(test)]
    pub fn set_armed(armed: bool) {
        ARMED_OVERRIDE.with(|slot| slot.set(Some(armed)));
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
        if !armed() {
            return false;
        }
        if !fired().lock().unwrap().insert(site.to_string()) {
            return false;
        }
        if std::env::var_os("SPACESTORAGE_TEST_FAILPOINT_CRASH").is_some() {
            // T235: crash at the seam inside the real daemon. `SIGKILL` cannot
            // be caught, blocked, or unwound, so no destructor and no flush can
            // hide the moment the seam models.
            // SAFETY: `kill(2)` on the own pid with `SIGKILL` never returns here.
            unsafe { libc::kill(libc::getpid(), libc::SIGKILL) };
            // Unreachable unless the signal is somehow not delivered; aborting
            // still crashes rather than letting the seam return and the test
            // pass on a clean error path.
            std::process::abort();
        }
        true
    }

    /// `SPACESTORAGE_TEST_FAILPOINT_ARM` (a path) gates the seam until the file
    /// exists. Unset means armed immediately, which is the pre-`T235` contract.
    fn armed() -> bool {
        #[cfg(test)]
        if let Some(armed) = ARMED_OVERRIDE.with(|slot| slot.get()) {
            return armed;
        }
        match std::env::var_os("SPACESTORAGE_TEST_FAILPOINT_ARM") {
            None => true,
            Some(path) => std::path::Path::new(&path).exists(),
        }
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
pub(crate) fn set_armed_for_test(armed: bool) {
    hooks::set_armed(armed);
}

#[cfg(test)]
pub(crate) fn clear_for_test() {
    hooks::clear();
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Mutex;

    /// The tests that touch a process-wide environment variable must not
    /// observe each other's mutation; the thread-local ones still take the lock
    /// so `fired` is not reset underneath an env-driven test.
    static ENV_LOCK: Mutex<()> = Mutex::new(());

    fn clear_env() {
        // SAFETY: the tests serialize environment access with `ENV_LOCK`.
        unsafe { std::env::remove_var("SPACESTORAGE_TEST_FAILPOINT") };
        unsafe { std::env::remove_var("SPACESTORAGE_TEST_FAILPOINT_ARM") };
        unsafe { std::env::remove_var("SPACESTORAGE_TEST_FAILPOINT_CRASH") };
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

    /// `T235`: the arm gate keeps the seam inert until the (out-of-process)
    /// test has let the real daemon acknowledge its rows. Driven through the
    /// thread-local override so this test never mutates the process environment
    /// a parallel engine test would read.
    #[test]
    fn arm_file_gates_the_seam_until_it_exists() {
        let _guard = ENV_LOCK.lock().unwrap();
        clear_for_test();
        set_for_test(site::S1_APPEND);

        set_armed_for_test(false);
        assert!(!hit(site::S1_APPEND), "the seam is inert while unarmed");
        assert!(!hit(site::S1_APPEND), "still inert on a second look");

        set_armed_for_test(true);
        assert!(hit(site::S1_APPEND), "the seam fires once armed");
        assert!(!hit(site::S1_APPEND), "still one-shot after arming");

        clear_for_test();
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
