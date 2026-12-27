use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime};

use crate::planner::is_within_keep_window;

use super::foundation::lexically_normalize;

/// Whether anything in the target was written inside the keep window. A build
/// writes into its target continuously, so this shows an active build that the
/// process scan can miss. Planning and apply share it, so a plan does not offer
/// what apply would refuse.
///
/// The walk reads metadata only and stops at the first recent write. An error,
/// including a path that vanished under the walk, is for the caller to treat as
/// activity. Symlinks are not followed and configured skips are not entered.
pub(crate) fn target_has_recent_write(
    target_root: &Path,
    skipped: &[PathBuf],
    now: SystemTime,
    window: Duration,
) -> io::Result<bool> {
    let skipped = skipped
        .iter()
        .map(|skip| lexically_normalize(skip))
        .collect::<Vec<_>>();
    let mut pending = vec![lexically_normalize(target_root)];
    while let Some(path) = pending.pop() {
        if skipped.iter().any(|skip| path.starts_with(skip)) {
            continue;
        }
        let metadata = fs::symlink_metadata(&path)?;
        if metadata.file_type().is_symlink() {
            continue;
        }
        if is_within_keep_window(metadata.modified()?, window, now) {
            return Ok(true);
        }
        if metadata.is_dir() {
            for entry in fs::read_dir(path)? {
                pending.push(entry?.path());
            }
        }
    }
    Ok(false)
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;

    #[test]
    fn a_write_is_recent_up_to_and_including_the_window_and_skips_are_not_entered() {
        let root = std::env::temp_dir().join(format!(
            "reclaim_recent_write_{}_{}",
            std::process::id(),
            SystemTime::now()
                .duration_since(SystemTime::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let written_at = SystemTime::UNIX_EPOCH + Duration::from_secs(1_000);
        let window = Duration::from_secs(60);
        fs::create_dir_all(root.join("deps")).unwrap();
        fs::create_dir_all(root.join("skipped")).unwrap();
        fs::write(root.join("deps/old"), b"old").unwrap();
        fs::write(root.join("skipped/new"), b"new").unwrap();
        std::os::unix::fs::symlink(root.join("skipped/new"), root.join("deps/link")).unwrap();
        for path in ["deps/old", "deps", "skipped", "."] {
            let file = fs::File::open(root.join(path)).unwrap();
            file.set_modified(written_at).unwrap();
        }
        let skipped = [root.join("deps/../skipped")];
        let recent = |age| target_has_recent_write(&root, &skipped, written_at + age, window);

        let at_the_window = recent(window);
        let past_the_window = recent(window + Duration::from_nanos(1));
        let without_the_skip = target_has_recent_write(&root, &[], written_at + 2 * window, window);
        fs::remove_dir_all(&root).unwrap();
        let vanished = recent(window);

        assert!(at_the_window.unwrap());
        assert!(!past_the_window.unwrap());
        assert!(without_the_skip.unwrap());
        assert!(vanished.is_err());
    }
}
