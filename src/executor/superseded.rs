use std::fs;
use std::path::Path;

use crate::cargo_layout::profile_of_object_directory;
use crate::persistence::PersistedPlanEntry;
use crate::superseded_objects::{self, SupersededObjects};

use super::cargo_lock::CargoCacheLock;
use super::directory_time::DirectoryTime;
use super::report::{ApplyEntryResult, ApplyEntryStatus};

pub(super) const ARTIFACT_CLASS: &str = "superseded_objects";

/// The entry's path is the directory holding the object sets, never a deletion
/// target. Re-running the inventory rule and matching its fingerprint proves the
/// files about to be removed are exactly the planned ones and are still superseded.
pub(super) fn revalidate(entry: &PersistedPlanEntry) -> Result<SupersededObjects, String> {
    let directory = Path::new(&entry.snapshot.path);
    crate::path_safety::require_real_directories(directory)
        .map_err(|reason| format!("skip_stale_plan: {reason}"))?;
    let Some(expected) = entry.snapshot.content_fingerprint.as_deref() else {
        return Err(
            "skip_stale_plan: superseded object fingerprint is missing; regenerate the plan"
                .to_string(),
        );
    };
    let current = superseded_objects::inspect(directory).map_err(|error| {
        format!(
            "skip_stale_plan: failed to inspect object directory {}: {error}",
            directory.display()
        )
    })?;
    if current.fingerprint != expected {
        return Err("skip_stale_plan: superseded object sets changed after planning".to_string());
    }
    Ok(current)
}

pub(super) fn delete_under_cargo_lock(entry: &PersistedPlanEntry) -> ApplyEntryResult {
    let result = |status, reason: String| {
        ApplyEntryResult::new(
            entry.snapshot.path.clone(),
            entry.action.clone(),
            status,
            entry.snapshot.size_bytes,
            reason,
        )
    };
    let directory = Path::new(&entry.snapshot.path);
    let Some(profile) = profile_of_object_directory(directory) else {
        return result(
            ApplyEntryStatus::SkipStalePlan,
            "skip_stale_plan: path is not a Cargo object directory".to_string(),
        );
    };
    if let Err(reason) = crate::path_safety::require_real_directories(directory) {
        return result(
            ApplyEntryStatus::SkipStalePlan,
            format!("skip_stale_plan: {reason}"),
        );
    }
    match CargoCacheLock::acquire(profile) {
        Ok(lock) => delete_locked(entry, directory, &lock),
        Err(reason) => result(ApplyEntryStatus::SkipLocked, reason),
    }
}

/// Borrowing the lock for the whole of revalidation and deletion means releasing
/// it early does not compile.
fn delete_locked(
    entry: &PersistedPlanEntry,
    directory: &Path,
    lock: &CargoCacheLock,
) -> ApplyEntryResult {
    let result = |status, reason: String| {
        ApplyEntryResult::new(
            entry.snapshot.path.clone(),
            entry.action.clone(),
            status,
            entry.snapshot.size_bytes,
            reason,
        )
    };
    let superseded = match revalidate(entry) {
        Ok(superseded) => superseded,
        Err(reason) => return result(ApplyEntryStatus::SkipStalePlan, reason),
    };
    // Removing an object writes the directory.
    let directory_time = DirectoryTime::read(directory);
    let restore_directory_time = |removed: usize| {
        if removed > 0
            && let Some(directory_time) = &directory_time
        {
            directory_time.restore(lock);
        }
    };
    for (removed, name) in superseded.file_names.iter().enumerate() {
        if let Err(error) = fs::remove_file(directory.join(name)) {
            restore_directory_time(removed);
            return result(
                ApplyEntryStatus::DeleteFailed,
                format!(
                    "delete_failed: removed {removed} of {} superseded objects, then failed on {name}: {error}",
                    superseded.file_names.len()
                ),
            );
        }
    }
    restore_directory_time(superseded.file_names.len());
    let mut deleted = result(
        ApplyEntryStatus::Deleted,
        format!("deleted {} superseded objects", superseded.file_names.len()),
    );
    deleted.deleted_bytes = Some(superseded.reclaimable_bytes);
    deleted
}
