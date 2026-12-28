//! Where Cargo keeps a crate's compiled output inside one profile directory.
//!
//! Older Cargo releases share `<profile>/deps/` between every crate. The
//! unit-based layout (seen with Cargo 1.100) gives each build unit its own
//! `<profile>/build/<package>/<unit hash>/` holding `out/`, `fingerprint/` and,
//! for a build script execution, `run/`. See Cargo's `compiler/layout.rs`.
//!
//! Unit detection is adapted from Li0k's cargo-reclaim fork (commit dfa63a7,
//! `src/cargo_layout.rs`).

use std::fs;
use std::io;
use std::path::{Path, PathBuf};

/// True when `package_dir` (`<profile>/build/<package>`) holds unit-layout build
/// units. In the old layout the same position is a `build/<package>-<hash>/`
/// build-script bucket with no intermediate hash directory.
pub(crate) fn has_build_units(package_dir: &Path) -> io::Result<bool> {
    Ok(!unit_directories(package_dir)?.is_empty())
}

/// The old layout's directories shared by every crate's compiled output.
const SHARED_OUTPUT_DIRECTORIES: [&str; 2] = ["deps", "examples"];

/// Directories that can hold the object files rustc writes for a crate in
/// `profile`: the old layout's shared directories and every unit's `out/`.
pub(crate) fn object_directories(profile: &Path) -> io::Result<Vec<PathBuf>> {
    let mut directories = Vec::new();
    for name in SHARED_OUTPUT_DIRECTORIES {
        let shared = profile.join(name);
        if is_directory(&shared)? {
            directories.push(shared);
        }
    }
    let build = profile.join("build");
    if is_directory(&build)? {
        for package in read_sorted(&build)? {
            for unit in unit_directories(&package)? {
                let out = unit.join("out");
                if is_directory(&out)? {
                    directories.push(out);
                }
            }
        }
    }
    Ok(directories)
}

/// The profile directory whose Cargo lock covers `object_directory`, when the
/// path has the shape [`object_directories`] produces.
pub(crate) fn profile_of_object_directory(object_directory: &Path) -> Option<&Path> {
    let parent = object_directory.parent()?;
    let name = object_directory.file_name()?;
    if SHARED_OUTPUT_DIRECTORIES
        .iter()
        .any(|shared| name == *shared)
    {
        return Some(parent);
    }
    if name != "out" || !is_unit_hash(parent.file_name()?.to_str()?) {
        return None;
    }
    let build = parent.parent()?.parent()?;
    (build.file_name()? == "build")
        .then(|| build.parent())
        .flatten()
}

/// Cargo's build locks in a profile directory. Cargo 1.95 holds `.cargo-lock`
/// exclusively for a whole build. Cargo 1.97 and later hold it shared and take
/// `.cargo-build-lock` exclusively, and with a separate `build.build-dir` the
/// profile that holds the objects and caches has only `.cargo-build-lock`.
/// The build lock comes first so a newer Cargo's shared lock is not disturbed
/// while it builds.
pub(crate) const CARGO_LOCK_FILES: [&str; 2] = [".cargo-build-lock", ".cargo-lock"];

/// True when Cargo has left either of its lock files in `profile`. Without one
/// nothing shows that Cargo locks the directory, and apply deletes nothing
/// there that needs the lock.
pub(crate) fn has_cargo_lock_file(profile: &Path) -> bool {
    CARGO_LOCK_FILES
        .iter()
        .any(|name| fs::symlink_metadata(profile.join(name)).is_ok())
}

/// The profile an incremental cache path belongs to: the parent of an
/// `incremental` ancestor that holds a Cargo lock file. Names and markers are
/// not evidence that Cargo locks the directory, so they are not consulted.
pub(crate) fn incremental_cache_profile(path: &Path) -> Option<&Path> {
    path.ancestors()
        .filter(|ancestor| {
            ancestor
                .file_name()
                .is_some_and(|name| name == "incremental")
        })
        .filter_map(Path::parent)
        .find(|profile| has_cargo_lock_file(profile))
}

fn unit_directories(package_dir: &Path) -> io::Result<Vec<PathBuf>> {
    if !is_directory(package_dir)? {
        return Ok(Vec::new());
    }
    let mut units = Vec::new();
    for child in read_sorted(package_dir)? {
        let named_like_unit = child
            .file_name()
            .and_then(|name| name.to_str())
            .is_some_and(is_unit_hash);
        // A partially completed unit may have only its output directory.
        if named_like_unit
            && is_directory(&child)?
            && (is_directory(&child.join("fingerprint"))?
                || is_directory(&child.join("run"))?
                || is_directory(&child.join("out"))?)
        {
            units.push(child);
        }
    }
    Ok(units)
}

fn is_unit_hash(name: &str) -> bool {
    name.len() == 16
        && name
            .bytes()
            .all(|byte| matches!(byte, b'0'..=b'9' | b'a'..=b'f'))
}

fn read_sorted(directory: &Path) -> io::Result<Vec<PathBuf>> {
    let mut children = fs::read_dir(directory)?
        .map(|entry| entry.map(|entry| entry.path()))
        .collect::<io::Result<Vec<_>>>()?;
    children.sort();
    Ok(children)
}

/// Symlinked directories are not followed: cleanup never acts through a link.
fn is_directory(path: &Path) -> io::Result<bool> {
    match fs::symlink_metadata(path) {
        Ok(metadata) => Ok(metadata.file_type().is_dir()),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(false),
        Err(error) => Err(error),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    struct Fixture(PathBuf);

    impl Fixture {
        fn new(name: &str) -> Self {
            let unique = std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos();
            let path = std::env::temp_dir().join(format!(
                "reclaim_layout_{name}_{}_{unique}",
                std::process::id()
            ));
            fs::create_dir_all(&path).unwrap();
            Self(path)
        }
    }

    impl Drop for Fixture {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    #[test]
    fn unit_layout_is_recognised_by_hash_directories_with_unit_contents() {
        let fixture = Fixture::new("units");
        let package = fixture.0.join("debug/build/serde");
        fs::create_dir_all(package.join("0123456789abcdef/out")).unwrap();
        assert!(has_build_units(&package).unwrap());
    }

    #[test]
    fn old_build_script_buckets_are_not_units() {
        let fixture = Fixture::new("buckets");
        let bucket = fixture.0.join("debug/build/serde-0123456789abcdef");
        fs::create_dir_all(bucket.join("out")).unwrap();
        fs::write(bucket.join("output"), "cargo:rerun-if-changed=build.rs").unwrap();
        assert!(!has_build_units(&bucket).unwrap());
        // A build script may create any directory name beneath `out/`.
        fs::create_dir_all(bucket.join("out/0123456789abcdef/out")).unwrap();
        assert!(!has_build_units(&bucket).unwrap());
        assert!(!has_build_units(&fixture.0.join("debug/build/missing")).unwrap());
    }

    #[test]
    fn object_directories_cover_both_layouts_and_resolve_back_to_the_profile() {
        let fixture = Fixture::new("objects");
        let profile = fixture.0.join("debug");
        let unit_out = profile.join("build/app/0123456789abcdef/out");
        fs::create_dir_all(profile.join("deps")).unwrap();
        fs::create_dir_all(profile.join("examples")).unwrap();
        fs::create_dir_all(&unit_out).unwrap();
        fs::create_dir_all(profile.join("build/app/0123456789abcdef/fingerprint")).unwrap();
        fs::create_dir_all(profile.join("build/script-0123456789abcdef/out")).unwrap();

        let directories = object_directories(&profile).unwrap();

        assert_eq!(
            directories,
            [profile.join("deps"), profile.join("examples"), unit_out]
        );
        for directory in &directories {
            assert_eq!(
                profile_of_object_directory(directory),
                Some(profile.as_path())
            );
        }
        assert_eq!(
            profile_of_object_directory(&profile.join("build/script-0123456789abcdef/out")),
            None
        );
        assert_eq!(
            profile_of_object_directory(&profile.join("incremental")),
            None
        );
    }
}
