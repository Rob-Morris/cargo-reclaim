use std::collections::HashSet;
use std::fs::{self, Metadata};
use std::io;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, MutexGuard};

use rayon::prelude::*;

use crate::error::{ReclaimError, ReclaimResult};
use crate::link_tally::LinkTally;
use crate::model::{PathKind, PathSnapshot};

use super::foundation::{InventoryOptions, is_configured_skipped, normalize_target_relative_child};

pub fn snapshot_path(
    path: impl AsRef<Path>,
    options: &InventoryOptions,
) -> ReclaimResult<PathSnapshot> {
    let path = path.as_ref();
    if path.as_os_str().is_empty() {
        return Err(ReclaimError::EmptyPath);
    }

    let mut walk = Walk::default();
    let measured = measure_path(path, options, &mut walk, true)?;

    PathSnapshot::with_details(
        path.to_path_buf(),
        measured.size_bytes,
        measured.path_kind,
        measured.modified,
    )
}

/// The disk a target directory uses, for comparing with a size limit.
///
/// A build may be removing files while this walks, so a path that is listed
/// and gone when it is read counts as nothing. Any other failure is returned:
/// a size that leaves out what could not be read would understate the target.
pub(crate) fn measure_target_size(path: &Path, options: &InventoryOptions) -> ReclaimResult<u64> {
    let mut walk = Walk {
        tolerate_vanished: true,
        ..Walk::default()
    };
    Ok(measure_path(path, options, &mut walk, true)?.size_bytes)
}

pub fn snapshot_path_parallel(
    path: impl AsRef<Path>,
    options: &InventoryOptions,
) -> ReclaimResult<PathSnapshot> {
    let path = path.as_ref();
    if path.as_os_str().is_empty() {
        return Err(ReclaimError::EmptyPath);
    }

    let walk = Arc::new(Mutex::new(Walk::default()));
    let measured = measure_path_parallel(path, options, &walk, true)?;

    PathSnapshot::with_details(
        path.to_path_buf(),
        measured.size_bytes,
        measured.path_kind,
        measured.modified,
    )
}

pub fn snapshot_target_relative_path(
    target_root: impl AsRef<Path>,
    child_path: impl AsRef<Path>,
    options: &InventoryOptions,
) -> ReclaimResult<PathSnapshot> {
    let target_root = target_root.as_ref();
    if target_root.as_os_str().is_empty() {
        return Err(ReclaimError::EmptyPath);
    }

    let child_path = normalize_target_relative_child(child_path.as_ref())?;
    snapshot_target_relative_path_from_normalized_child(target_root, &child_path, options)
}

pub(super) fn snapshot_target_relative_path_from_normalized_child(
    target_root: impl AsRef<Path>,
    child_path: &Path,
    options: &InventoryOptions,
) -> ReclaimResult<PathSnapshot> {
    let target_root = target_root.as_ref();
    if target_root.as_os_str().is_empty() {
        return Err(ReclaimError::EmptyPath);
    }

    let full_path = target_root.join(child_path);
    let mut walk = Walk::default();
    let measured = measure_path(
        &full_path,
        options,
        &mut walk,
        options.deep_directory_measurement,
    )?;
    // A directory candidate is sized by what deleting it frees, so files with a
    // link outside it are left out. A file candidate keeps its length, which
    // apply compares to detect a changed file.
    let size_bytes = if measured.path_kind == PathKind::Directory {
        measured
            .size_bytes
            .saturating_sub(walk.links.surviving_bytes())
    } else {
        measured.size_bytes
    };

    PathSnapshot::with_details(full_path, size_bytes, measured.path_kind, measured.modified)
}

/// What one measurement has already met: directories, so a followed symlink
/// cycle ends, and hard-linked files, so each is counted once.
#[derive(Default)]
struct Walk {
    directories: HashSet<PathBuf>,
    links: LinkTally,
    tolerate_vanished: bool,
}

struct MeasuredPath {
    size_bytes: u64,
    path_kind: PathKind,
    modified: Option<std::time::SystemTime>,
}

fn measure_path(
    path: &Path,
    options: &InventoryOptions,
    walk: &mut Walk,
    deep_directory_measurement: bool,
) -> ReclaimResult<MeasuredPath> {
    measure_path_with_symlink_policy(path, options, walk, deep_directory_measurement, true)
}

fn measure_path_with_symlink_policy(
    path: &Path,
    options: &InventoryOptions,
    walk: &mut Walk,
    deep_directory_measurement: bool,
    reject_unfollowed_symlink: bool,
) -> ReclaimResult<MeasuredPath> {
    let metadata = symlink_metadata(path)?;

    if metadata.file_type().is_symlink() {
        if !options.follow_symlinks {
            if reject_unfollowed_symlink {
                return Err(ReclaimError::InventorySymlinkNotFollowed {
                    path: path.to_path_buf(),
                });
            }
            return Ok(MeasuredPath {
                size_bytes: metadata.len(),
                path_kind: PathKind::Symlink,
                modified: metadata.modified().ok(),
            });
        }

        return measure_followed_path(path, options, walk, deep_directory_measurement);
    }

    measure_from_metadata(path, metadata, options, walk, deep_directory_measurement)
}

fn measure_followed_path(
    path: &Path,
    options: &InventoryOptions,
    walk: &mut Walk,
    deep_directory_measurement: bool,
) -> ReclaimResult<MeasuredPath> {
    let metadata = fs::metadata(path).map_err(|error| inventory_read_error(path, error))?;
    measure_from_metadata(path, metadata, options, walk, deep_directory_measurement)
}

fn measure_from_metadata(
    path: &Path,
    metadata: Metadata,
    options: &InventoryOptions,
    walk: &mut Walk,
    deep_directory_measurement: bool,
) -> ReclaimResult<MeasuredPath> {
    let modified = metadata.modified().ok();

    if metadata.is_file() {
        return Ok(MeasuredPath {
            size_bytes: walk.links.count(&metadata),
            path_kind: PathKind::File,
            modified,
        });
    }

    if metadata.is_dir() {
        let size_bytes = if deep_directory_measurement {
            measure_directory(path, options, walk)?
        } else {
            metadata.len()
        };
        return Ok(MeasuredPath {
            size_bytes,
            path_kind: PathKind::Directory,
            modified,
        });
    }

    Ok(MeasuredPath {
        size_bytes: metadata.len(),
        path_kind: PathKind::Unknown,
        modified,
    })
}

fn measure_directory(
    path: &Path,
    options: &InventoryOptions,
    walk: &mut Walk,
) -> ReclaimResult<u64> {
    let canonical_path =
        fs::canonicalize(path).map_err(|error| inventory_read_error(path, error))?;
    if !walk.directories.insert(canonical_path) {
        return Ok(0);
    }

    let mut size_bytes = 0_u64;
    for entry in fs::read_dir(path).map_err(|error| inventory_read_error(path, error))? {
        let entry = entry.map_err(|error| inventory_read_error(path, error))?;
        if is_configured_skipped(&entry.path(), options) {
            continue;
        }
        match measure_path_with_symlink_policy(&entry.path(), options, walk, true, false) {
            Ok(measured) => size_bytes = size_bytes.saturating_add(measured.size_bytes),
            Err(ReclaimError::MissingInventoryPath { .. }) if walk.tolerate_vanished => {}
            Err(error) => return Err(error),
        }
    }

    Ok(size_bytes)
}

fn symlink_metadata(path: &Path) -> ReclaimResult<Metadata> {
    fs::symlink_metadata(path).map_err(|error| {
        if error.kind() == io::ErrorKind::NotFound {
            ReclaimError::MissingInventoryPath {
                path: path.to_path_buf(),
            }
        } else {
            inventory_read_error(path, error)
        }
    })
}

fn inventory_read_error(path: &Path, error: io::Error) -> ReclaimError {
    if error.kind() == io::ErrorKind::NotFound {
        ReclaimError::MissingInventoryPath {
            path: path.to_path_buf(),
        }
    } else {
        ReclaimError::InventoryRead {
            path: path.to_path_buf(),
            message: error.to_string(),
        }
    }
}

type SharedWalk = Arc<Mutex<Walk>>;

fn measure_path_parallel(
    path: &Path,
    options: &InventoryOptions,
    walk: &SharedWalk,
    deep_directory_measurement: bool,
) -> ReclaimResult<MeasuredPath> {
    measure_path_parallel_with_symlink_policy(path, options, walk, deep_directory_measurement, true)
}

fn measure_path_parallel_with_symlink_policy(
    path: &Path,
    options: &InventoryOptions,
    walk: &SharedWalk,
    deep_directory_measurement: bool,
    reject_unfollowed_symlink: bool,
) -> ReclaimResult<MeasuredPath> {
    let metadata = symlink_metadata(path)?;

    if metadata.file_type().is_symlink() {
        if !options.follow_symlinks {
            if reject_unfollowed_symlink {
                return Err(ReclaimError::InventorySymlinkNotFollowed {
                    path: path.to_path_buf(),
                });
            }
            return Ok(MeasuredPath {
                size_bytes: metadata.len(),
                path_kind: PathKind::Symlink,
                modified: metadata.modified().ok(),
            });
        }

        return measure_followed_path_parallel(path, options, walk, deep_directory_measurement);
    }

    measure_from_metadata_parallel(path, metadata, options, walk, deep_directory_measurement)
}

fn measure_followed_path_parallel(
    path: &Path,
    options: &InventoryOptions,
    walk: &SharedWalk,
    deep_directory_measurement: bool,
) -> ReclaimResult<MeasuredPath> {
    let metadata = fs::metadata(path).map_err(|error| inventory_read_error(path, error))?;
    measure_from_metadata_parallel(path, metadata, options, walk, deep_directory_measurement)
}

fn measure_from_metadata_parallel(
    path: &Path,
    metadata: Metadata,
    options: &InventoryOptions,
    walk: &SharedWalk,
    deep_directory_measurement: bool,
) -> ReclaimResult<MeasuredPath> {
    let modified = metadata.modified().ok();

    if metadata.is_file() {
        return Ok(MeasuredPath {
            size_bytes: lock_walk(path, walk)?.links.count(&metadata),
            path_kind: PathKind::File,
            modified,
        });
    }

    if metadata.is_dir() {
        let size_bytes = if deep_directory_measurement {
            measure_directory_parallel(path, options, walk)?
        } else {
            metadata.len()
        };
        return Ok(MeasuredPath {
            size_bytes,
            path_kind: PathKind::Directory,
            modified,
        });
    }

    Ok(MeasuredPath {
        size_bytes: metadata.len(),
        path_kind: PathKind::Unknown,
        modified,
    })
}

fn measure_directory_parallel(
    path: &Path,
    options: &InventoryOptions,
    walk: &SharedWalk,
) -> ReclaimResult<u64> {
    let canonical_path =
        fs::canonicalize(path).map_err(|error| inventory_read_error(path, error))?;
    {
        if !lock_walk(path, walk)?.directories.insert(canonical_path) {
            return Ok(0);
        }
    }

    let mut child_paths = Vec::new();
    for entry in fs::read_dir(path).map_err(|error| inventory_read_error(path, error))? {
        let entry = entry.map_err(|error| inventory_read_error(path, error))?;
        let child_path = entry.path();
        if is_configured_skipped(&child_path, options) {
            continue;
        }
        child_paths.push(child_path);
    }

    child_paths
        .into_par_iter()
        .try_fold(
            || 0_u64,
            |size_bytes, child_path| {
                let measured = measure_path_parallel_with_symlink_policy(
                    &child_path,
                    options,
                    walk,
                    true,
                    false,
                )?;
                Ok(size_bytes.saturating_add(measured.size_bytes))
            },
        )
        .try_reduce(|| 0_u64, |left, right| Ok(left.saturating_add(right)))
}

fn lock_walk<'a>(path: &Path, walk: &'a SharedWalk) -> ReclaimResult<MutexGuard<'a, Walk>> {
    walk.lock().map_err(|error| ReclaimError::InventoryRead {
        path: path.to_path_buf(),
        message: error.to_string(),
    })
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;

    // A dangling link that is followed is listed by its directory and missing
    // when read, which is what a file removed during the walk looks like.
    #[test]
    fn a_target_size_leaves_out_a_path_that_vanishes_during_the_walk() {
        let target = std::env::temp_dir().join(format!(
            "reclaim_target_size_{}_{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        fs::create_dir_all(target.join("debug")).unwrap();
        fs::write(target.join("debug/kept"), [0; 7]).unwrap();
        std::os::unix::fs::symlink(target.join("gone"), target.join("debug/vanished")).unwrap();
        let options = InventoryOptions {
            follow_symlinks: true,
            ..InventoryOptions::default()
        };

        let size = measure_target_size(&target, &options);
        let snapshot = snapshot_path(&target, &options);
        fs::remove_dir_all(&target).unwrap();

        assert_eq!(size, Ok(7));
        assert!(matches!(
            snapshot,
            Err(ReclaimError::MissingInventoryPath { .. })
        ));
    }
}
