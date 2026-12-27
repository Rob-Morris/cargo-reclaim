//! Hard-link aware byte accounting for one measurement.
//!
//! rustc hard-links each object file between the incremental cache and the
//! output directory, so adding up file lengths counts the same bytes once per
//! directory entry. A tally counts each file once, and knows which files still
//! have a link outside the measured tree and therefore survive its deletion.

use std::collections::HashMap;
use std::fs::Metadata;

#[derive(Debug, Default)]
pub(crate) struct LinkTally {
    linked_files: HashMap<FileId, LinkedFile>,
}

#[derive(Debug)]
struct LinkedFile {
    len: u64,
    links_total: u64,
    links_seen: u64,
}

impl LinkTally {
    /// Bytes this regular file adds to the measured total: its length the first
    /// time the file is met, and nothing for further links to it.
    pub(crate) fn count(&mut self, metadata: &Metadata) -> u64 {
        let Some((id, links_total)) = hard_link_identity(metadata) else {
            return metadata.len();
        };
        let file = self.linked_files.entry(id).or_insert(LinkedFile {
            len: metadata.len(),
            links_total,
            links_seen: 0,
        });
        file.links_seen += 1;
        if file.links_seen == 1 { file.len } else { 0 }
    }

    /// Counted bytes that deleting everything measured would not release,
    /// because another link to the file exists elsewhere.
    pub(crate) fn surviving_bytes(&self) -> u64 {
        self.linked_files
            .values()
            .filter(|file| file.links_seen < file.links_total)
            .fold(0, |total, file| total.saturating_add(file.len))
    }
}

type FileId = (u64, u64);

/// The identity and link count of a file with more than one link. Files with a
/// single link need no bookkeeping.
#[cfg(unix)]
fn hard_link_identity(metadata: &Metadata) -> Option<(FileId, u64)> {
    use std::os::unix::fs::MetadataExt;
    (metadata.nlink() > 1).then(|| ((metadata.dev(), metadata.ino()), metadata.nlink()))
}

/// The standard library exposes no stable file identity outside Unix, so every
/// directory entry is counted there, as it was before links were tallied.
#[cfg(not(unix))]
fn hard_link_identity(_metadata: &Metadata) -> Option<(FileId, u64)> {
    None
}

#[cfg(all(test, unix))]
mod tests {
    use std::fs;

    use super::*;

    #[test]
    fn links_are_counted_once_and_survive_until_every_link_is_measured() {
        let directory = std::env::temp_dir().join(format!(
            "reclaim_link_tally_{}_{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        fs::create_dir_all(&directory).unwrap();
        fs::write(directory.join("single"), [0; 5]).unwrap();
        fs::write(directory.join("first"), [0; 100]).unwrap();
        fs::hard_link(directory.join("first"), directory.join("second")).unwrap();
        let metadata = |name: &str| fs::symlink_metadata(directory.join(name)).unwrap();

        let mut tally = LinkTally::default();
        let counted = tally.count(&metadata("single")) + tally.count(&metadata("first"));
        let surviving_with_one_link_unmeasured = tally.surviving_bytes();
        let recounted = tally.count(&metadata("second"));
        let surviving_with_every_link_measured = tally.surviving_bytes();
        fs::remove_dir_all(&directory).unwrap();

        assert_eq!(counted, 105);
        assert_eq!(surviving_with_one_link_unmeasured, 100);
        assert_eq!(recounted, 0);
        assert_eq!(surviving_with_every_link_measured, 0);
    }
}
