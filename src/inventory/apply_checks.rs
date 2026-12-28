//! What apply checks again, read while planning.
//!
//! Apply refuses an entry whose target has a recent write, and an entry that
//! needs Cargo's profile lock where there is no lock file. A plan that offers
//! such an entry spends a reclaim budget on it and frees nothing, so every
//! inventory records the same facts on its candidates for the planner.

use std::path::{Path, PathBuf};
use std::time::SystemTime;

use crate::cargo_layout::{
    has_cargo_lock_file, incremental_cache_profile, profile_of_object_directory,
};
use crate::model::ArtifactClass;
use crate::planner::{PlannerCandidate, PlannerOptions, is_within_keep_window};

use super::recent_write::target_has_recent_write;

/// Record on one target's candidates whether the target has a recent write and
/// whether the profile of a lock-protected candidate can be locked.
pub(crate) fn note_apply_checks(
    candidates: &mut [PlannerCandidate],
    target_root: &Path,
    skipped: &[PathBuf],
    options: &PlannerOptions,
    now: SystemTime,
) {
    for candidate in candidates.iter_mut() {
        candidate.cargo_lock_missing = !lock_file_is_present(candidate);
    }

    // Superseded objects are exempt from the activity check, so a target that
    // offers nothing else is not examined.
    if !candidates.iter().any(is_activity_checked) {
        return;
    }
    let newest_known = candidates
        .iter()
        .filter(|candidate| is_activity_checked(candidate))
        .filter_map(|candidate| candidate.snapshot.modified.max(candidate.newest_write))
        .max();
    let mut newest = newest_known;
    let mut error = None;
    // A disruptive trigger waives the check, at planning and at apply alike.
    // A write already known to be recent needs no walk to confirm it.
    if let Some(window) = options.recent_write_keep_window
        && !options.interrupt_active_build
        && !newest_known.is_some_and(|newest| is_within_keep_window(newest, window, now))
    {
        match target_has_recent_write(target_root, skipped, now, window) {
            Ok(true) => newest = Some(now),
            Ok(false) => {}
            // A walk that fails, as when a build removes a file under it,
            // cannot show the target is idle.
            Err(cause) => error = Some(cause.to_string()),
        }
    }
    for candidate in candidates
        .iter_mut()
        .filter(|candidate| is_activity_checked(candidate))
    {
        candidate.target_newest_modified = newest;
        candidate.target_write_error = error.clone();
    }
}

fn is_activity_checked(candidate: &PlannerCandidate) -> bool {
    candidate.artifact_class != ArtifactClass::SupersededObjects
}

/// Whether apply can take Cargo's locks for a candidate that needs them. Apply
/// resolves the profile from the path in the same way.
fn lock_file_is_present(candidate: &PlannerCandidate) -> bool {
    let path = candidate.snapshot.path.as_path();
    match candidate.artifact_class {
        ArtifactClass::Incremental | ArtifactClass::StaleIncremental => {
            incremental_cache_profile(path).is_some()
        }
        ArtifactClass::SupersededObjects => {
            profile_of_object_directory(path).is_some_and(has_cargo_lock_file)
        }
        _ => true,
    }
}
