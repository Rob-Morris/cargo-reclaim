use std::io;
use std::path::{Path, PathBuf};

use crate::cargo_layout::object_directories;
use crate::error::{ReclaimError, ReclaimResult};
use crate::model::{ArtifactClass, PathKind, PathSnapshot, TargetEvidence};
use crate::planner::{PlannerCandidate, TargetContext};
use crate::superseded_objects;

use super::foundation::{InventoryOptions, overlaps_configured_skip};
use super::profiles::profile_directories;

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

/// Add the groups to a per-file inventory, replacing the file candidates they
/// cover. The groups go first: apply works through a plan in order, and
/// deleting another file of an object directory before its group changes what
/// the directory's sets look like, so the group would no longer match the plan.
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
    candidates.splice(0..0, groups.into_iter().map(|group| group.candidate));
    Ok(())
}

fn read_error(path: &Path, error: io::Error) -> ReclaimError {
    ReclaimError::InventoryRead {
        path: path.to_path_buf(),
        message: error.to_string(),
    }
}
