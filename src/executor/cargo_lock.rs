use std::fs::{self, File, OpenOptions};
use std::path::Path;

use fs2::FileExt;

/// Held through revalidation and deletion. The lock file sits beside the
/// profile's artifact directories and is never deleted.
pub(super) struct CargoCacheLock {
    file: File,
}

impl CargoCacheLock {
    /// Take `<profile>/.cargo-lock` without waiting. Cargo holds it for the whole
    /// of a build that writes the profile, so a busy profile is reported, not raced.
    pub(super) fn acquire(profile: &Path) -> Result<Self, String> {
        crate::path_safety::require_real_directories(profile)?;
        let lock_path = profile.join(".cargo-lock");
        match fs::symlink_metadata(&lock_path) {
            Ok(metadata) if !metadata.is_file() || metadata.file_type().is_symlink() => {
                return Err("Cargo lock is not a regular non-symlink file".to_string());
            }
            Ok(_) => {}
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
            Err(error) => return Err(format!("cannot inspect Cargo lock: {error}")),
        }
        let mut options = OpenOptions::new();
        options.read(true).write(true).create(true).truncate(false);
        #[cfg(windows)]
        {
            use std::os::windows::fs::OpenOptionsExt;
            // Keep read/write sharing for Cargo, but deny delete/rename sharing.
            // This pins the lock path to our open handle on Windows.
            options.share_mode(0x0000_0001 | 0x0000_0002);
        }
        let file = options
            .open(&lock_path)
            .map_err(|error| format!("cannot open Cargo lock: {error}"))?;
        FileExt::try_lock_exclusive(&file)
            .map_err(|error| format!("Cargo profile is busy or cannot be locked: {error}"))?;
        let guard = Self { file };
        crate::path_safety::require_real_directories(profile)?;
        verify_lock_identity(&guard.file, &lock_path)?;
        Ok(guard)
    }
}

impl Drop for CargoCacheLock {
    fn drop(&mut self) {
        // A forked/duplicated descriptor may outlive this finite operation.
        // Closing our descriptor alone would leave the shared Unix lock held.
        let _ = FileExt::unlock(&self.file);
    }
}

/// The profile an incremental cache path belongs to: the parent of its
/// `incremental` ancestor.
pub(super) fn incremental_cache_profile(path: &Path) -> Option<&Path> {
    let profiles = || {
        path.ancestors()
            .filter(|ancestor| {
                ancestor
                    .file_name()
                    .is_some_and(|name| name == "incremental")
            })
            .filter_map(Path::parent)
    };
    profiles()
        .find(|profile| fs::symlink_metadata(profile.join(".cargo-lock")).is_ok())
        .or_else(|| {
            profiles().find(|profile| {
                let Some(root) = profile.parent() else {
                    return false;
                };
                profile
                    .file_name()
                    .is_some_and(|name| name == "debug" || name == "release")
                    || root.file_name().is_some_and(|name| name == "target")
                    || root.join(".rustc_info.json").is_file()
                    || root.join("CACHEDIR.TAG").is_file()
                    || (root
                        .file_name()
                        .and_then(|name| name.to_str())
                        .is_some_and(|name| name.matches('-').count() >= 2)
                        && root.parent().is_some_and(|parent| {
                            parent.file_name().is_some_and(|name| name == "target")
                                || parent.join(".rustc_info.json").is_file()
                                || parent.join("CACHEDIR.TAG").is_file()
                        }))
            })
        })
}

#[cfg(unix)]
fn verify_lock_identity(file: &File, path: &Path) -> Result<(), String> {
    use std::os::unix::fs::MetadataExt;
    let held = file.metadata().map_err(|error| error.to_string())?;
    let current = fs::symlink_metadata(path).map_err(|error| error.to_string())?;
    if !current.is_file()
        || current.file_type().is_symlink()
        || held.dev() != current.dev()
        || held.ino() != current.ino()
    {
        return Err("Cargo lock identity changed while acquiring it".to_string());
    }
    Ok(())
}

#[cfg(windows)]
fn verify_lock_identity(_file: &File, path: &Path) -> Result<(), String> {
    // The open handle denies FILE_SHARE_DELETE, so a regular lock file cannot
    // be removed or replaced until the guard is dropped.
    let metadata = fs::symlink_metadata(path).map_err(|error| error.to_string())?;
    if !metadata.is_file() || metadata.file_type().is_symlink() {
        return Err("Cargo lock is not a regular non-symlink file".to_string());
    }
    Ok(())
}

#[cfg(not(any(unix, windows)))]
fn verify_lock_identity(_file: &File, _path: &Path) -> Result<(), String> {
    Err(
        "native Cargo cache lock identity verification is currently supported only on Unix and Windows"
            .to_string(),
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[cfg(unix)]
    #[test]
    fn dropping_guard_releases_lock_while_a_duplicate_descriptor_survives() {
        let directory = std::env::temp_dir().join(format!(
            "reclaim_duplicate_lock_{}_{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        fs::create_dir_all(directory.join("target/debug/incremental")).unwrap();
        let profile = directory.canonicalize().unwrap().join("target/debug");
        let guard = CargoCacheLock::acquire(&profile).unwrap();
        let inherited = guard.file.try_clone().unwrap();
        drop(guard);
        let successor = CargoCacheLock::acquire(&profile);
        assert!(
            successor.is_ok(),
            "completed maintenance must release the lock even if a descriptor was inherited"
        );
        drop(successor);
        drop(inherited);
        fs::remove_dir_all(directory).unwrap();
    }

    #[cfg(windows)]
    #[test]
    fn held_lock_cannot_be_replaced() {
        let directory = std::env::temp_dir().join(format!(
            "reclaim_windows_lock_{}_{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let profile = directory.join("target/debug");
        fs::create_dir_all(profile.join("incremental")).unwrap();
        let lock_path = profile.join(".cargo-lock");
        let guard = CargoCacheLock::acquire(&profile).unwrap();
        assert!(fs::remove_file(&lock_path).is_err());
        assert!(fs::rename(&lock_path, directory.join("moved-lock")).is_err());
        drop(guard);
        fs::remove_file(&lock_path).unwrap();
        fs::remove_dir_all(directory).unwrap();
    }
}
