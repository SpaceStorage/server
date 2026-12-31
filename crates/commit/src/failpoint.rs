//! Deterministic crash/sync seams for the unified commit path (`030` P9-14).
//!
//! Active only in `debug_assertions` builds. Production release binaries compile
//! [`block_at_site`] to a no-op with no environment read on the hot path.
//!
//! Environment (all optional; inert unless set together):
//!
//! - `SPACESTORAGE_COMMIT_FAILPOINT` names the site (see [`site`]).
//! - `SPACESTORAGE_COMMIT_FAILPOINT_FIFO` is a POSIX fifo path. On the first hit
//!   the process writes `{fifo}.hit` with the site name, opens the fifo for read,
//!   and blocks until the harness writes one byte. That lets an out-of-process
//!   test observe the seam without timing sleeps and `SIGKILL` while the
//!   coordinator still holds an incomplete client reply.

/// Stable seam names operational tests arm on a `spacestoraged` child.
pub mod site {
    /// Durable quorum returned `Ok`; handler has not rendered the wire reply.
    pub const AFTER_DURABLE_COMMIT_BEFORE_CLIENT_REPLY: &str =
        "after_durable_commit_before_client_reply";
    /// `NodeCommit` is about to dial replicas; durability is not owed yet.
    pub const BEFORE_DURABLE_COMMIT: &str = "before_durable_commit";
}

/// Block when the named site is armed and synchronized through the fifo gate.
#[inline(always)]
pub fn block_at_site(site: &str) {
    #[cfg(debug_assertions)]
    block_at_site_inner(site);
    #[cfg(not(debug_assertions))]
    let _ = site;
}

#[cfg(debug_assertions)]
fn block_at_site_inner(site: &str) {
    use std::collections::BTreeSet;
    use std::fs::OpenOptions;
    use std::io::{Read, Write};
    use std::sync::{Mutex, OnceLock};

    static FIRED: OnceLock<Mutex<BTreeSet<String>>> = OnceLock::new();

    let wanted = match std::env::var("SPACESTORAGE_COMMIT_FAILPOINT") {
        Ok(value) => value,
        Err(_) => return,
    };
    if wanted != site {
        return;
    }
    let Ok(fifo) = std::env::var("SPACESTORAGE_COMMIT_FAILPOINT_FIFO") else {
        return;
    };
    let fired = FIRED.get_or_init(|| Mutex::new(BTreeSet::new()));
    if !fired.lock().expect("failpoint fired").insert(site.to_string()) {
        return;
    }
    let hit_path = format!("{fifo}.hit");
    if let Ok(mut file) = OpenOptions::new()
        .create(true)
        .write(true)
        .truncate(true)
        .open(&hit_path)
    {
        let _ = writeln!(file, "{site}");
    }
    // Opening the fifo and reading the release byte both block. Doing that on a
    // Tokio worker stalls accept loops on a small runtime (`threads 2` in the
    // process harness): the paused rename then leaves admin HTTP unanswered.
    block_without_stalling_runtime(|| {
        let Ok(mut reader) = OpenOptions::new().read(true).open(&fifo) else {
            return;
        };
        let mut byte = [0u8; 1];
        let _ = reader.read(&mut byte);
    });
}

/// Run a blocking failpoint wait without occupying a multi-thread Tokio worker.
#[cfg(debug_assertions)]
fn block_without_stalling_runtime(wait: impl FnOnce()) {
    match tokio::runtime::Handle::try_current() {
        Ok(handle)
            if handle.runtime_flavor() == tokio::runtime::RuntimeFlavor::MultiThread =>
        {
            tokio::task::block_in_place(wait);
        }
        _ => wait(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs::{self, OpenOptions};
    use std::io::Write;
    use std::thread;

    fn mkfifo(path: &std::path::Path) {
        let p = path.to_str().expect("utf8 path");
        let status = std::process::Command::new("mkfifo")
            .arg(p)
            .status()
            .expect("mkfifo");
        assert!(status.success(), "mkfifo {p}");
    }

    #[test]
    fn fifo_gate_blocks_once_per_site() {
        let dir = tempfile::tempdir().expect("tempdir");
        let fifo = dir.path().join("gate.fifo");
        mkfifo(&fifo);
        unsafe {
            std::env::set_var("SPACESTORAGE_COMMIT_FAILPOINT", site::BEFORE_DURABLE_COMMIT);
            std::env::set_var(
                "SPACESTORAGE_COMMIT_FAILPOINT_FIFO",
                fifo.to_string_lossy().as_ref(),
            );
        }
        let site_name = site::BEFORE_DURABLE_COMMIT;
        let fifo_path = fifo.clone();
        let worker = thread::spawn(move || {
            block_at_site(site_name);
            block_at_site(site_name);
        });
        let mut writer = OpenOptions::new()
            .write(true)
            .open(&fifo_path)
            .expect("open fifo write end");
        let hit = dir.path().join("gate.fifo.hit");
        while !hit.is_file() {
            thread::yield_now();
        }
        writer.write_all(b"x").expect("release seam");
        worker.join().expect("worker join");
        unsafe {
            std::env::remove_var("SPACESTORAGE_COMMIT_FAILPOINT");
            std::env::remove_var("SPACESTORAGE_COMMIT_FAILPOINT_FIFO");
        }
        let body = fs::read_to_string(&hit).expect("hit file");
        assert!(body.contains(site::BEFORE_DURABLE_COMMIT));
    }
}