//! Keeps cargo-reclaim's own writes from reading as a build.
//!
//! Deleting a file updates the time of the directory that held it, and so does
//! creating a lock file. The recent-write check reads a directory's time as
//! activity, because a build that only reuses objects leaves no newer file.
//! Left alone, each cleanup would protect the target's caches from the next
//! one for a whole keep window.

use std::fs;
use std::path::{Path, PathBuf};
use std::time::SystemTime;

use super::cargo_lock::CargoCacheLock;

/// A directory's modification time, read before cargo-reclaim changes the
/// directory so that it can be put back afterwards.
pub(super) struct DirectoryTime {
    directory: PathBuf,
    modified: SystemTime,
}

impl DirectoryTime {
    /// `None` when the path is not a real directory or its time cannot be
    /// read. Nothing is restored then, and the directory looks written.
    pub(super) fn read(directory: &Path) -> Option<Self> {
        let metadata = fs::symlink_metadata(directory).ok()?;
        Some(Self {
            directory: directory.to_path_buf(),
            modified: metadata.is_dir().then(|| metadata.modified().ok())??,
        })
    }

    pub(super) fn modified(&self) -> SystemTime {
        self.modified
    }

    /// Put the time back. Only the holder of the profile's Cargo locks may do
    /// this: with Cargo excluded since the time was read, the change being
    /// undone is cargo-reclaim's own.
    ///
    /// A failure is ignored. The directory then keeps its new time and the
    /// target's caches are protected for longer, never less. Platforms that
    /// cannot open a directory for this, such as Windows, always take that path.
    pub(super) fn restore(&self, _lock: &CargoCacheLock) {
        let _ = fs::File::open(&self.directory)
            .and_then(|directory| directory.set_modified(self.modified));
    }
}
