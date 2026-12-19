//! Scratch directories that last until the test process exits (#3039).
//!
//! A `tempfile::TempDir` held by a test goes when the test's body returns.
//! That's too early when something the test started keeps running: a
//! leader loop or a blocking write still in flight creates its files again
//! after the delete, and they stay in `$TMPDIR` for good. It's also
//! awkward when a restart test stops a node and starts it on the same
//! directory, through helpers that don't know when the test ends.
//!
//! Nextest runs every test in its own process, so the process's exit is
//! the test's end. The directories here live under one root per process,
//! and the C library's `atexit` removes the root when the process exits,
//! after the async runtime and its tasks are gone. The test harness calls
//! `exit` whether the test passed or failed; only a kill (a nextest
//! timeout) skips it. Under `cargo test`, where one process runs many
//! tests, the directories pile up until that process ends.
//!
//! Included in the library's tests with `#[path]` from `src/lib.rs`, and in
//! an integration test with `#[path = "support/process_scratch.rs"] mod
//! process_scratch;`.

#![allow(dead_code)]

use std::path::{Path, PathBuf};
use std::sync::OnceLock;

static ROOT: OnceLock<tempfile::TempDir> = OnceLock::new();

extern "C" fn remove_root() {
    // A `static` is never dropped, so the `TempDir` in it never deletes
    // itself; this does, as the process exits.
    if let Some(root) = ROOT.get() {
        let _ = std::fs::remove_dir_all(root.path());
    }
}

/// This process's scratch root, created on first use and removed when the
/// process exits.
pub fn process_root() -> &'static Path {
    ROOT.get_or_init(|| {
        // SAFETY: `atexit` takes a pointer to a function with no arguments
        // and no return value, which `remove_root` is. It only reads a
        // `OnceLock` that is set by the time it runs and removes a
        // directory; it never unwinds into C (`remove_dir_all` returns its
        // errors, and they're ignored).
        let registered = unsafe { libc::atexit(remove_root) };
        assert_eq!(registered, 0, "cannot register the scratch root's removal");
        tempfile::Builder::new()
            .prefix("rb-scratch-")
            .tempdir()
            .unwrap()
    })
    .path()
}

/// A fresh, empty directory that lasts until the process exits.
pub fn process_scratch_dir() -> PathBuf {
    tempfile::Builder::new()
        .tempdir_in(process_root())
        .unwrap()
        // The root's removal at exit takes this with it.
        .keep()
}

/// A [`process_scratch_dir`] with `TempDir`'s `path()`, for a fixture that
/// returned a `TempDir` and whose callers only read its path. Dropping it
/// deletes nothing; the process's exit does.
#[derive(Debug)]
pub struct ScratchDir(PathBuf);

impl ScratchDir {
    /// A fresh, empty directory that lasts until the process exits.
    pub fn new() -> Self {
        Self(process_scratch_dir())
    }

    /// The directory's path.
    pub fn path(&self) -> &Path {
        &self.0
    }
}

impl Default for ScratchDir {
    fn default() -> Self {
        Self::new()
    }
}
