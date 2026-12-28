use std::fs::{self, File, OpenOptions};
use std::path::Path;

use fs2::FileExt;

use super::directory_time::DirectoryTime;

/// Cargo's build locks in a profile directory. Cargo 1.95 holds `.cargo-lock`
/// exclusively for a whole build. Cargo 1.97 and later hold it shared and take
/// `.cargo-build-lock` exclusively, and with a separate `build.build-dir` the
/// profile that holds the objects and caches has only `.cargo-build-lock`.
/// Holding both exclusively excludes every one of them. The build lock comes
/// first so a newer Cargo's shared lock is not disturbed while it builds.
const LOCK_FILES: [&str; 2] = [".cargo-build-lock", ".cargo-lock"];

/// Held through revalidation and deletion. The lock files sit beside the
/// profile's artifact directories and are never deleted.
pub(super) struct CargoCacheLock {
    files: Vec<File>,
}

impl CargoCacheLock {
    /// Take both of the profile's lock files without waiting, so a busy profile
    /// is reported, not raced. A profile with neither file was never built by
    /// Cargo as far as can be shown, so nothing is created or deleted there.
    /// When either exists the other is created: locking only the files that
    /// exist would leave a stray old `.cargo-lock` racing a newer Cargo.
    ///
    /// A created lock file is a write to the profile directory, which reads as
    /// a build. Once both locks are held the profile gets its earlier time
    /// back and the new file is given the same time.
    pub(super) fn acquire(profile: &Path) -> Result<Self, String> {
        crate::path_safety::require_real_directories(profile)?;
        if !has_lock_file(profile) {
            return Err(format!(
                "profile {} has no Cargo lock file, so a running build cannot be excluded",
                profile.display()
            ));
        }
        for name in LOCK_FILES {
            match fs::symlink_metadata(profile.join(name)) {
                Ok(metadata) if !metadata.is_file() || metadata.file_type().is_symlink() => {
                    return Err(format!(
                        "Cargo lock {name} is not a regular non-symlink file"
                    ));
                }
                Ok(_) => {}
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
                Err(error) => {
                    return Err(format!("cannot inspect Cargo lock {name}: {error}"));
                }
            }
        }
        // Dropping the guard on any failure below releases what was taken.
        let mut guard = Self { files: Vec::new() };
        let profile_time = DirectoryTime::read(profile);
        let mut created_files = Vec::new();
        for name in LOCK_FILES {
            let (file, created) = open_or_create_lock_file(&profile.join(name))
                .map_err(|error| format!("cannot open Cargo lock {name}: {error}"))?;
            if created {
                created_files.push(guard.files.len());
            }
            FileExt::try_lock_exclusive(&file).map_err(|error| {
                if error.raw_os_error() == fs2::lock_contended_error().raw_os_error() {
                    format!(
                        "profile is busy: {name} is held by another process, most likely a Cargo build"
                    )
                } else {
                    format!("cannot lock Cargo lock {name}: {error}")
                }
            })?;
            guard.files.push(file);
        }
        crate::path_safety::require_real_directories(profile)?;
        for (file, name) in guard.files.iter().zip(LOCK_FILES) {
            verify_lock_identity(file, &profile.join(name))?;
        }
        if let Some(profile_time) = profile_time.filter(|_| !created_files.is_empty()) {
            for index in created_files {
                // Failing leaves the file looking new, which only protects.
                let _ = guard.files[index].set_modified(profile_time.modified());
            }
            profile_time.restore(&guard);
        }
        Ok(guard)
    }
}

/// Open a lock file, creating it when it is missing. The second value says
/// whether this call created it, decided by the filesystem and not by a check
/// made beforehand.
fn open_or_create_lock_file(path: &Path) -> std::io::Result<(File, bool)> {
    use std::io::ErrorKind;
    let existing = || lock_file_options().open(path).map(|file| (file, false));
    match existing() {
        Err(error) if error.kind() == ErrorKind::NotFound => {}
        opened => return opened,
    }
    match lock_file_options().create_new(true).open(path) {
        // Another process created it in between: open that one.
        Err(error) if error.kind() == ErrorKind::AlreadyExists => existing(),
        created => created.map(|file| (file, true)),
    }
}

#[cfg(test)]
fn open_lock_file(path: &Path) -> std::io::Result<File> {
    open_or_create_lock_file(path).map(|(file, _)| file)
}

fn lock_file_options() -> OpenOptions {
    let mut options = OpenOptions::new();
    options.read(true).write(true);
    #[cfg(windows)]
    {
        use std::os::windows::fs::OpenOptionsExt;
        // Keep read/write sharing for Cargo, but deny delete/rename sharing.
        // This pins the lock path to our open handle on Windows.
        options.share_mode(0x0000_0001 | 0x0000_0002);
    }
    options
}

impl Drop for CargoCacheLock {
    fn drop(&mut self) {
        // A forked/duplicated descriptor may outlive this finite operation.
        // Closing our descriptor alone would leave the shared Unix lock held.
        for file in &self.files {
            let _ = FileExt::unlock(file);
        }
    }
}

/// True when Cargo has left either of its lock files in `profile`.
fn has_lock_file(profile: &Path) -> bool {
    LOCK_FILES
        .iter()
        .any(|name| fs::symlink_metadata(profile.join(name)).is_ok())
}

/// The profile an incremental cache path belongs to: the parent of an
/// `incremental` ancestor that holds a Cargo lock file. Names and markers are
/// not evidence that Cargo locks the directory, so they are not consulted.
pub(super) fn incremental_cache_profile(path: &Path) -> Option<&Path> {
    path.ancestors()
        .filter(|ancestor| {
            ancestor
                .file_name()
                .is_some_and(|name| name == "incremental")
        })
        .filter_map(Path::parent)
        .find(|profile| has_lock_file(profile))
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

    struct Fixture(std::path::PathBuf);

    impl Fixture {
        /// A profile directory, with the named lock files already present.
        fn profile(name: &str, lock_files: &[&str]) -> Self {
            let directory = std::env::temp_dir().canonicalize().unwrap().join(format!(
                "reclaim_lock_{name}_{}_{}",
                std::process::id(),
                std::time::SystemTime::now()
                    .duration_since(std::time::UNIX_EPOCH)
                    .unwrap()
                    .as_nanos()
            ));
            fs::create_dir_all(directory.join("target/debug/incremental")).unwrap();
            let fixture = Self(directory);
            for lock_file in lock_files {
                fs::write(fixture.path().join(lock_file), b"").unwrap();
            }
            fixture
        }

        fn path(&self) -> std::path::PathBuf {
            self.0.join("target/debug")
        }

        fn hold(&self, lock_file: &str) -> File {
            let file = open_lock_file(&self.path().join(lock_file)).unwrap();
            FileExt::try_lock_exclusive(&file).unwrap();
            file
        }
    }

    impl Drop for Fixture {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    #[test]
    fn a_profile_without_any_lock_file_is_refused_and_nothing_is_created() {
        let fixture = Fixture::profile("absent", &[]);
        let refused = CargoCacheLock::acquire(&fixture.path());
        assert!(refused.is_err_and(|reason| reason.contains("no Cargo lock file")));
        for name in LOCK_FILES {
            assert!(!fixture.path().join(name).exists(), "{name} was created");
        }
        assert_eq!(
            incremental_cache_profile(&fixture.path().join("incremental/session")),
            None
        );
    }

    #[test]
    fn either_lock_file_identifies_the_profile_and_both_are_then_taken() {
        for present in LOCK_FILES {
            let fixture = Fixture::profile("either", &[present]);
            let profile = fixture.path();
            assert_eq!(
                incremental_cache_profile(&profile.join("incremental/session")),
                Some(profile.as_path())
            );
            let guard = CargoCacheLock::acquire(&profile).unwrap();
            for name in LOCK_FILES {
                let other = open_lock_file(&profile.join(name)).unwrap();
                assert!(
                    FileExt::try_lock_exclusive(&other).is_err(),
                    "{name} is not held when only {present} existed"
                );
            }
            drop(guard);
        }
    }

    fn modified(path: &Path) -> std::time::SystemTime {
        fs::symlink_metadata(path).unwrap().modified().unwrap()
    }

    // Creating the second lock file writes the profile directory. Left alone,
    // the new time and the new file both read as a build.
    #[cfg(unix)]
    #[test]
    fn a_created_lock_file_leaves_the_profile_looking_as_old_as_it_was() {
        let built = std::time::SystemTime::UNIX_EPOCH + std::time::Duration::from_secs(1_000);
        for present in LOCK_FILES {
            let fixture = Fixture::profile("times", &[present]);
            let profile = fixture.path();
            let existing = profile.join(present);
            let existing_time = built + std::time::Duration::from_secs(5);
            fs::File::open(&existing)
                .unwrap()
                .set_modified(existing_time)
                .unwrap();
            fs::File::open(&profile)
                .unwrap()
                .set_modified(built)
                .unwrap();

            drop(CargoCacheLock::acquire(&profile).unwrap());

            assert_eq!(modified(&profile), built, "profile, with {present}");
            assert_eq!(modified(&existing), existing_time, "{present}");
            for name in LOCK_FILES {
                if name != present {
                    assert_eq!(modified(&profile.join(name)), built, "created {name}");
                }
            }
        }
    }

    // Without the locks nothing shows that the change is ours alone, so a
    // refused profile keeps the time the new lock file gave it.
    #[cfg(unix)]
    #[test]
    fn a_refused_profile_does_not_get_its_earlier_time_back() {
        let built = std::time::SystemTime::UNIX_EPOCH + std::time::Duration::from_secs(1_000);
        let fixture = Fixture::profile("times_refused", &[".cargo-lock"]);
        let profile = fixture.path();
        let build = fixture.hold(".cargo-lock");
        fs::File::open(&profile)
            .unwrap()
            .set_modified(built)
            .unwrap();

        let refused = CargoCacheLock::acquire(&profile);

        assert!(refused.is_err_and(|reason| reason.contains("busy")));
        assert!(profile.join(".cargo-build-lock").is_file());
        assert!(modified(&profile) > built);
        drop(build);
    }

    // Each Cargo version's exclusive lock, on its own, must refuse the profile:
    // `.cargo-lock` for 1.95, `.cargo-build-lock` for 1.97 and later.
    #[test]
    fn a_build_holding_either_lock_file_makes_the_profile_busy() {
        for held in LOCK_FILES {
            let fixture = Fixture::profile("busy", &LOCK_FILES);
            let build = fixture.hold(held);
            let refused = CargoCacheLock::acquire(&fixture.path());
            assert!(
                refused.is_err_and(|reason| reason.contains("busy") && reason.contains(held)),
                "holding {held} did not refuse the profile"
            );
            // The lock taken before the refusal must not stay held.
            FileExt::unlock(&build).unwrap();
            for name in LOCK_FILES {
                drop(fixture.hold(name));
            }
        }
    }

    // The lock would be taken, and files then deleted, in whatever directory
    // the link names.
    #[cfg(unix)]
    #[test]
    fn a_profile_reached_through_a_symlink_is_refused_before_any_lock_is_opened() {
        let fixture = Fixture::profile("redirected", &[]);
        let elsewhere = fixture.0.join("elsewhere");
        fs::create_dir_all(&elsewhere).unwrap();
        fs::write(elsewhere.join(".cargo-lock"), b"").unwrap();
        fs::remove_dir_all(fixture.path()).unwrap();
        std::os::unix::fs::symlink(&elsewhere, fixture.path()).unwrap();

        assert!(CargoCacheLock::acquire(&fixture.path()).is_err());
        assert!(!elsewhere.join(".cargo-build-lock").exists());
    }

    // Newer Cargo holds `.cargo-lock` shared for the whole build.
    #[cfg(unix)]
    #[test]
    fn a_shared_holder_makes_the_profile_busy() {
        let fixture = Fixture::profile("shared", &[".cargo-lock"]);
        let build = open_lock_file(&fixture.path().join(".cargo-lock")).unwrap();
        FileExt::try_lock_shared(&build).unwrap();
        let refused = CargoCacheLock::acquire(&fixture.path());
        assert!(refused.is_err_and(|reason| reason.contains("busy")));
    }

    #[cfg(unix)]
    #[test]
    fn a_symlinked_or_replaced_lock_file_is_refused() {
        use std::os::unix::fs::symlink;
        for name in LOCK_FILES {
            let fixture = Fixture::profile("symlink", &[]);
            let outside = fixture.0.join("outside");
            fs::write(&outside, b"untouched").unwrap();
            symlink(&outside, fixture.path().join(name)).unwrap();
            let refused = CargoCacheLock::acquire(&fixture.path());
            assert!(
                refused.is_err_and(|reason| reason.contains("not a regular non-symlink file")),
                "{name}"
            );
        }
        let fixture = Fixture::profile("replaced", &LOCK_FILES);
        for name in LOCK_FILES {
            let path = fixture.path().join(name);
            let held = open_lock_file(&path).unwrap();
            assert_eq!(verify_lock_identity(&held, &path), Ok(()));
            fs::remove_file(&path).unwrap();
            fs::write(&path, b"").unwrap();
            assert!(
                verify_lock_identity(&held, &path).is_err(),
                "a replaced {name} was accepted"
            );
        }
    }

    #[cfg(unix)]
    #[test]
    fn dropping_guard_releases_lock_while_a_duplicate_descriptor_survives() {
        let fixture = Fixture::profile("duplicate", &[".cargo-lock"]);
        let profile = fixture.path();
        let guard = CargoCacheLock::acquire(&profile).unwrap();
        let inherited = guard
            .files
            .iter()
            .map(|file| file.try_clone().unwrap())
            .collect::<Vec<_>>();
        drop(guard);
        let successor = CargoCacheLock::acquire(&profile);
        assert!(
            successor.is_ok(),
            "completed maintenance must release the lock even if a descriptor was inherited"
        );
        drop(successor);
        drop(inherited);
    }

    #[cfg(windows)]
    #[test]
    fn held_lock_cannot_be_replaced() {
        let fixture = Fixture::profile("windows", &[".cargo-lock"]);
        let profile = fixture.path();
        let guard = CargoCacheLock::acquire(&profile).unwrap();
        for name in LOCK_FILES {
            let lock_path = profile.join(name);
            assert!(fs::remove_file(&lock_path).is_err());
            assert!(fs::rename(&lock_path, fixture.0.join("moved-lock")).is_err());
        }
        drop(guard);
    }
}
