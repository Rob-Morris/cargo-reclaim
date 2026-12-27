//! Where a target directory keeps its profiles.

use std::fs;
use std::io;
use std::path::{Path, PathBuf};

use crate::classifier::classify_target_relative_path;
use crate::error::{ReclaimError, ReclaimResult};
use crate::model::ArtifactClass;

use super::foundation::{InventoryOptions, is_configured_skipped};

/// Profile directories sit directly under the target root or under a target
/// triple. The classifier decides which names can be profiles; a triple's name
/// can also be a profile's, so both depths are always considered.
pub(super) fn profile_directories(
    target_root: &Path,
    options: &InventoryOptions,
) -> ReclaimResult<Vec<PathBuf>> {
    let mut profiles = Vec::new();
    for (path, name) in child_directories(target_root, options)? {
        for (nested_path, nested_name) in child_directories(&path, options)? {
            if is_profile(&name.join(nested_name)) {
                profiles.push(nested_path);
            }
        }
        if is_profile(&name) {
            profiles.push(path);
        }
    }
    Ok(profiles)
}

/// A profile is where an `incremental` directory is a cache. A cache is not
/// itself a profile, though the classifier calls everything inside it a cache.
fn is_profile(target_relative: &Path) -> bool {
    classify_target_relative_path(target_relative.join("incremental")) == ArtifactClass::Incremental
        && classify_target_relative_path(target_relative) != ArtifactClass::Incremental
}

/// The real directories in `directory`, as path and name, leaving out symlinks
/// and configured skips. A directory that no longer exists has none.
pub(super) fn child_directories(
    directory: &Path,
    options: &InventoryOptions,
) -> ReclaimResult<Vec<(PathBuf, PathBuf)>> {
    let entries = match fs::read_dir(directory) {
        Ok(entries) => entries,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(error) => return Err(read_error(directory, error)),
    };
    let mut children = Vec::new();
    for entry in entries {
        let entry = entry.map_err(|error| read_error(directory, error))?;
        let path = entry.path();
        let is_directory = entry
            .file_type()
            .map_err(|error| read_error(&path, error))?
            .is_dir();
        if is_directory && !is_configured_skipped(&path, options) {
            children.push((path, PathBuf::from(entry.file_name())));
        }
    }
    children.sort();
    Ok(children)
}

fn read_error(path: &Path, error: io::Error) -> ReclaimError {
    ReclaimError::InventoryRead {
        path: path.to_path_buf(),
        message: error.to_string(),
    }
}
