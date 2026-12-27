use std::fs;
use std::io;
use std::path::{Path, PathBuf};

use crate::cargo_layout::object_directories;
use crate::classifier::classify_target_relative_path;
use crate::error::{ReclaimError, ReclaimResult};
use crate::model::{ArtifactClass, PathKind, PathSnapshot, TargetEvidence};
use crate::planner::{PlannerCandidate, TargetContext};
use crate::superseded_objects;

use super::foundation::{InventoryOptions, is_configured_skipped, lexically_normalize};

/// One candidate per directory keeps plans small: a busy crate leaves thousands
/// of superseded objects in a single `deps/` or unit `out/` directory.
pub(crate) struct SupersededObjectGroup {
    pub candidate: PlannerCandidate,
    /// The files the candidate stands for, so a per-file inventory of the same
    /// directory does not plan them a second time.
    pub files: Vec<PathBuf>,
}

pub(crate) fn superseded_object_groups(
    target_root: &Path,
    evidence: &TargetEvidence,
    context: &TargetContext,
    options: &InventoryOptions,
) -> ReclaimResult<Vec<SupersededObjectGroup>> {
    let mut groups = Vec::new();
    for profile in profile_directories(target_root, options)? {
        let directories = match object_directories(&profile) {
            Ok(directories) => directories,
            Err(error) if error.kind() == io::ErrorKind::NotFound => continue,
            Err(error) => return Err(read_error(&profile, error)),
        };
        for directory in directories {
            if overlaps_configured_skip(&directory, options) {
                continue;
            }
            let superseded = match superseded_objects::inspect(&directory) {
                Ok(superseded) => superseded,
                Err(error) if error.kind() == io::ErrorKind::NotFound => continue,
                Err(error) => return Err(read_error(&directory, error)),
            };
            if superseded.file_names.is_empty() {
                continue;
            }
            let snapshot = PathSnapshot::with_details(
                &directory,
                superseded.reclaimable_bytes,
                PathKind::Directory,
                None,
            )?;
            groups.push(SupersededObjectGroup {
                candidate: PlannerCandidate::new(
                    snapshot,
                    ArtifactClass::SupersededObjects,
                    evidence.clone(),
                )
                .with_target_context(context.clone()),
                files: superseded
                    .file_names
                    .iter()
                    .map(|name| directory.join(name))
                    .collect(),
            });
        }
    }
    Ok(groups)
}

/// Add the groups to a per-file inventory, replacing the file candidates they cover.
pub(crate) fn append_superseded_object_candidates(
    target_root: &Path,
    evidence: &TargetEvidence,
    context: &TargetContext,
    options: &InventoryOptions,
    candidates: &mut Vec<PlannerCandidate>,
) -> ReclaimResult<()> {
    let groups = superseded_object_groups(target_root, evidence, context, options)?;
    let grouped_files: std::collections::HashSet<&Path> = groups
        .iter()
        .flat_map(|group| group.files.iter().map(PathBuf::as_path))
        .collect();
    candidates.retain(|candidate| !grouped_files.contains(candidate.snapshot.path.as_path()));
    candidates.extend(groups.into_iter().map(|group| group.candidate));
    Ok(())
}

/// Profile directories sit directly under the target root or under a target
/// triple. The classifier decides which names can be profiles; a triple's name
/// can also be a profile's, so both depths are always considered.
fn profile_directories(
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

fn is_profile(target_relative: &Path) -> bool {
    classify_target_relative_path(target_relative.join("incremental")) == ArtifactClass::Incremental
}

fn child_directories(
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

/// A skip at, above or inside the directory protects the whole group.
fn overlaps_configured_skip(directory: &Path, options: &InventoryOptions) -> bool {
    let directory = lexically_normalize(directory);
    is_configured_skipped(&directory, options)
        || options
            .skipped_paths
            .iter()
            .any(|skip| lexically_normalize(skip).starts_with(&directory))
}

fn read_error(path: &Path, error: io::Error) -> ReclaimError {
    ReclaimError::InventoryRead {
        path: path.to_path_buf(),
        message: error.to_string(),
    }
}
