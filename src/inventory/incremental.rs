use std::fs;
use std::path::Path;
use std::time::SystemTime;

use crate::classifier::classify_target_relative_path;
use crate::error::{ReclaimError, ReclaimResult};
use crate::link_tally::LinkTally;
use crate::model::{ArtifactClass, PathKind, PathSnapshot, TargetEvidence};
use crate::planner::{PlannerCandidate, TargetContext};

use super::foundation::{InventoryOptions, is_configured_skipped, lexically_normalize};

/// Measure only incremental caches; do not enumerate dependency artifacts.
pub(crate) fn incremental_candidates(
    root: &Path,
    evidence: &TargetEvidence,
    context: &TargetContext,
    options: &InventoryOptions,
) -> ReclaimResult<Vec<PlannerCandidate>> {
    let mut candidates = Vec::new();
    collect_profiles(root, root, 0, evidence, context, options, &mut candidates)?;
    Ok(candidates)
}

fn collect_profiles(
    root: &Path,
    directory: &Path,
    depth: usize,
    evidence: &TargetEvidence,
    context: &TargetContext,
    options: &InventoryOptions,
    candidates: &mut Vec<PlannerCandidate>,
) -> ReclaimResult<()> {
    for entry in fs::read_dir(directory).map_err(|error| read_error(directory, error))? {
        let entry = entry.map_err(|error| read_error(directory, error))?;
        let path = entry.path();
        let metadata = match fs::symlink_metadata(&path) {
            Ok(metadata) => metadata,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => continue,
            Err(error) => return Err(read_error(&path, error)),
        };
        if !metadata.is_dir()
            || metadata.file_type().is_symlink()
            || is_configured_skipped(&path, options)
        {
            continue;
        }
        let relative = path
            .strip_prefix(root)
            .map_err(|error| ReclaimError::InventoryRead {
                path: path.clone(),
                message: error.to_string(),
            })?;
        let class = classify_target_relative_path(relative);
        if class == ArtifactClass::Incremental && depth > 0 {
            let normalized_path = lexically_normalize(&path);
            if options
                .skipped_paths
                .iter()
                .any(|skip| lexically_normalize(skip).starts_with(&normalized_path))
            {
                continue;
            }
            let (bytes, newest) = measure_incremental(&path)?;
            let snapshot = PathSnapshot::with_details(
                &path,
                bytes,
                PathKind::Directory,
                metadata.modified().ok(),
            )?;
            let mut candidate = PlannerCandidate::new(snapshot, class, evidence.clone())
                .with_target_context(context.clone());
            candidate.target_newest_modified = newest;
            candidates.push(candidate);
        } else if depth < 2 && class == ArtifactClass::Unknown {
            collect_profiles(
                root,
                &path,
                depth + 1,
                evidence,
                context,
                options,
                candidates,
            )?;
        }
    }
    Ok(())
}

/// The bytes deleting the cache frees and its newest descendant write. Objects
/// the cache shares with an output directory through hard links survive it.
pub(crate) fn measure_incremental(path: &Path) -> ReclaimResult<(u64, Option<SystemTime>)> {
    let mut links = LinkTally::default();
    let (bytes, newest) = measure_cache_path(path, &mut links)?;
    Ok((bytes.saturating_sub(links.surviving_bytes()), newest))
}

fn measure_cache_path(
    path: &Path,
    links: &mut LinkTally,
) -> ReclaimResult<(u64, Option<SystemTime>)> {
    let metadata = fs::symlink_metadata(path).map_err(|error| read_error(path, error))?;
    if metadata.file_type().is_symlink() {
        return Err(ReclaimError::InventorySymlinkNotFollowed {
            path: path.to_path_buf(),
        });
    }
    let mut newest = metadata.modified().ok();
    if metadata.is_file() {
        return Ok((links.count(&metadata), newest));
    }
    if !metadata.is_dir() {
        return Ok((metadata.len(), newest));
    }
    let mut total = 0_u64;
    for entry in fs::read_dir(path).map_err(|error| read_error(path, error))? {
        let entry = entry.map_err(|error| read_error(path, error))?;
        let (bytes, modified) = measure_cache_path(&entry.path(), links)?;
        total = total.saturating_add(bytes);
        newest = newest.max(modified);
    }
    Ok((total, newest))
}

fn read_error(path: &Path, error: std::io::Error) -> ReclaimError {
    if error.kind() == std::io::ErrorKind::NotFound {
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
