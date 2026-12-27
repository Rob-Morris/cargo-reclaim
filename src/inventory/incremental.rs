use std::fs;
use std::path::Path;
use std::time::SystemTime;

use crate::classifier::classify_target_relative_path;
use crate::error::{ReclaimError, ReclaimResult};
use crate::link_tally::LinkTally;
use crate::model::{ArtifactClass, PathKind, PathSnapshot, TargetEvidence};
use crate::planner::{PlannerCandidate, TargetContext};

use super::foundation::{InventoryOptions, overlaps_configured_skip};
use super::profiles::{child_directories, profile_directories};

/// Measure only incremental caches; do not enumerate dependency artifacts.
pub(crate) fn incremental_candidates(
    root: &Path,
    evidence: &TargetEvidence,
    context: &TargetContext,
    options: &InventoryOptions,
) -> ReclaimResult<Vec<PlannerCandidate>> {
    let mut candidates = Vec::new();
    for profile in profile_directories(root, options)? {
        for (path, _) in child_directories(&profile, options)? {
            let relative =
                path.strip_prefix(root)
                    .map_err(|error| ReclaimError::InventoryRead {
                        path: path.clone(),
                        message: error.to_string(),
                    })?;
            if classify_target_relative_path(relative) == ArtifactClass::Incremental
                && !overlaps_configured_skip(&path, options)
            {
                candidates.push(cache_candidate(&path, evidence, context)?);
            }
        }
    }
    Ok(candidates)
}

fn cache_candidate(
    path: &Path,
    evidence: &TargetEvidence,
    context: &TargetContext,
) -> ReclaimResult<PlannerCandidate> {
    let metadata = fs::symlink_metadata(path).map_err(|error| read_error(path, error))?;
    let (bytes, newest) = measure_incremental(path)?;
    let snapshot =
        PathSnapshot::with_details(path, bytes, PathKind::Directory, metadata.modified().ok())?;
    let mut candidate =
        PlannerCandidate::new(snapshot, ArtifactClass::Incremental, evidence.clone())
            .with_target_context(context.clone());
    candidate.target_newest_modified = newest;
    Ok(candidate)
}

/// The bytes deleting the cache frees and its newest descendant write. Objects
/// the cache shares with an output directory through hard links survive it.
///
/// Only the cache itself must be a real directory. Deletion removes a link
/// inside it without following it, so such a link is measured as the link, as
/// the saved fingerprint and the deleted-bytes count also do.
pub(crate) fn measure_incremental(path: &Path) -> ReclaimResult<(u64, Option<SystemTime>)> {
    let metadata = fs::symlink_metadata(path).map_err(|error| read_error(path, error))?;
    if metadata.file_type().is_symlink() {
        return Err(ReclaimError::InventorySymlinkNotFollowed {
            path: path.to_path_buf(),
        });
    }
    let mut links = LinkTally::default();
    let (bytes, newest) = measure_cache_path(path, &metadata, &mut links)?;
    Ok((bytes.saturating_sub(links.surviving_bytes()), newest))
}

fn measure_cache_path(
    path: &Path,
    metadata: &fs::Metadata,
    links: &mut LinkTally,
) -> ReclaimResult<(u64, Option<SystemTime>)> {
    let mut newest = metadata.modified().ok();
    if metadata.is_file() {
        return Ok((links.count(metadata), newest));
    }
    if !metadata.is_dir() {
        return Ok((metadata.len(), newest));
    }
    let mut total = 0_u64;
    for entry in fs::read_dir(path).map_err(|error| read_error(path, error))? {
        let child = entry.map_err(|error| read_error(path, error))?.path();
        let metadata = fs::symlink_metadata(&child).map_err(|error| read_error(&child, error))?;
        let (bytes, modified) = measure_cache_path(&child, &metadata, links)?;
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
