use std::fs;
use std::path::{Component, Path, PathBuf};

/// A path in the one form in which two paths can be compared: absolute, with
/// `.` and `..` resolved by name. A relative path is taken from the working
/// directory, so `project/target` and `/work/project/target` compare equal
/// when run from `/work`. Symlinks are not resolved. The result is for
/// comparing only: displayed and saved paths keep the form they were given in.
pub(crate) fn comparable(path: &Path) -> PathBuf {
    match std::path::absolute(path) {
        Ok(absolute) => lexically_normalize(&absolute),
        // An empty path, or no working directory to resolve against.
        Err(_) => lexically_normalize(path),
    }
}

/// True when `path` is `ancestor` or lies inside it.
pub(crate) fn is_at_or_inside(path: &Path, ancestor: &Path) -> bool {
    comparable(path).starts_with(comparable(ancestor))
}

/// True when one path is the other or lies inside it.
pub(crate) fn overlap(left: &Path, right: &Path) -> bool {
    let (left, right) = (comparable(left), comparable(right));
    left.starts_with(&right) || right.starts_with(&left)
}

pub(crate) fn lexically_normalize(path: &Path) -> PathBuf {
    let mut normalized = PathBuf::new();

    for component in path.components() {
        match component {
            Component::CurDir => {}
            Component::ParentDir => {
                // `/..` is `/`; only a relative path can lead with `..`.
                if !normalized.pop() && !normalized.has_root() {
                    normalized.push(component.as_os_str());
                }
            }
            _ => normalized.push(component.as_os_str()),
        }
    }

    normalized
}

/// Leaf metadata does not reveal whether resolving its parents follows a symlink.
/// Reject redirected ancestry before validating or removing a planned path.
pub(crate) fn reject_symlink_ancestors(path: &Path) -> Result<(), String> {
    let absolute = std::path::absolute(path)
        .map_err(|error| format!("failed to resolve deletion path: {error}"))?;
    match absolute.parent() {
        Some(parent) => require_real_directories(parent),
        None => Ok(()),
    }
}

/// Require `directory` and every ancestor to be a real directory. The one
/// exception is a platform-owned alias (see [`trusted_system_alias`]), which an
/// unprivileged process cannot retarget.
pub(crate) fn require_real_directories(directory: &Path) -> Result<(), String> {
    let absolute = std::path::absolute(directory)
        .map_err(|error| format!("failed to resolve deletion path: {error}"))?;
    for ancestor in absolute.ancestors() {
        let metadata = fs::symlink_metadata(ancestor).map_err(|error| {
            format!("failed to inspect ancestor {}: {error}", ancestor.display())
        })?;
        if metadata.file_type().is_symlink() {
            if trusted_system_alias(ancestor) {
                continue;
            }
            return Err(format!("path ancestor {} is a symlink", ancestor.display()));
        }
        if !metadata.is_dir() {
            return Err(format!(
                "path ancestor {} is not a directory",
                ancestor.display()
            ));
        }
    }
    Ok(())
}

/// macOS ships `/var` and `/tmp` as root-owned symlinks into `/private`, so
/// every temporary and per-user cache path crosses one. Accept exactly those,
/// and only while they still resolve to the system location.
fn trusted_system_alias(path: &Path) -> bool {
    #[cfg(target_os = "macos")]
    {
        let expected = match path.to_str() {
            Some("/var") => Path::new("/private/var"),
            Some("/tmp") => Path::new("/private/tmp"),
            _ => return false,
        };
        fs::canonicalize(path).is_ok_and(|resolved| resolved == expected)
    }
    #[cfg(not(target_os = "macos"))]
    {
        let _ = path;
        false
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    // The filesystem resolves `/..` to `/`. A skip written that way must still
    // match, or the path it names is not protected.
    #[cfg(unix)]
    #[test]
    fn parent_components_above_the_root_stay_at_the_root() {
        assert_eq!(comparable(Path::new("/../work/a")), Path::new("/work/a"));
        assert!(is_at_or_inside(
            Path::new("/work/a/target"),
            Path::new("/work/../../../work/a")
        ));
        assert_eq!(lexically_normalize(Path::new("../a")), Path::new("../a"));
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn system_temp_alias_is_accepted_but_user_symlinks_are_not() {
        use std::os::unix::fs::symlink;
        let base = Path::new("/tmp").join(format!("reclaim_path_safety_{}", std::process::id()));
        let real = base.join("real");
        fs::create_dir_all(real.join("child")).unwrap();
        assert_eq!(reject_symlink_ancestors(&real.join("child/file")), Ok(()));
        symlink(&real, base.join("alias")).unwrap();
        let rejected = reject_symlink_ancestors(&base.join("alias/child/file"));
        fs::remove_dir_all(&base).unwrap();
        assert!(rejected.is_err_and(|reason| reason.contains("is a symlink")));
    }

    #[cfg(unix)]
    #[test]
    fn parent_components_cannot_hide_a_symlinked_ancestor() {
        use std::os::unix::fs::symlink;
        let base = std::env::temp_dir()
            .canonicalize()
            .unwrap()
            .join(format!("reclaim_path_safety_dots_{}", std::process::id()));
        fs::create_dir_all(base.join("real/inner")).unwrap();
        symlink(base.join("real/inner"), base.join("alias")).unwrap();
        let rejected = reject_symlink_ancestors(&base.join("alias/../file"));
        fs::remove_dir_all(&base).unwrap();
        assert!(rejected.is_err_and(|reason| reason.contains("is a symlink")));
    }
}
