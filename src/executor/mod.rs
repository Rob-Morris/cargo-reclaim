mod activity;
mod cargo_lock;
mod directory_time;
mod report;
mod revalidate;
mod superseded;

pub use report::{ApplyEntryResult, ApplyEntryStatus, ApplyReport, ApplyTotals};

use std::time::SystemTime;

use crate::persistence::{
    PersistedPlan, PersistedPlanEntry, PlanPersistenceResult, ensure_plan_usable,
};

use crate::planner::is_within_keep_window;

use self::activity::ApplyActivity;
use self::directory_time::DirectoryTime;
use self::revalidate::{delete_revalidated_entry, not_planned_for_deletion, revalidate_entry};

pub fn validate_persisted_plan_for_apply(
    document: &PersistedPlan,
    now: SystemTime,
) -> PlanPersistenceResult<ApplyReport> {
    ensure_plan_usable(document, now)?;
    Ok(ApplyReport::new(
        document.id.clone(),
        collect_revalidated_entries(document, now),
    ))
}

pub fn execute_persisted_plan_apply(
    document: &PersistedPlan,
    now: SystemTime,
) -> PlanPersistenceResult<ApplyReport> {
    execute_immediate_plan_apply(document, now, false)
}

/// Only an in-memory request may bypass activity protection. Saved plans do not
/// carry this authorization, and all file snapshot checks still apply.
pub(crate) fn execute_immediate_plan_apply(
    document: &PersistedPlan,
    now: SystemTime,
    interrupt_active_build: bool,
) -> PlanPersistenceResult<ApplyReport> {
    ensure_plan_usable(document, now)?;
    Ok(ApplyReport::executed(
        document.id.clone(),
        collect_deleted_entries(document, now, interrupt_active_build),
    ))
}

fn collect_revalidated_entries(document: &PersistedPlan, now: SystemTime) -> Vec<ApplyEntryResult> {
    let mut activity = ApplyActivity::new(document, now);
    document
        .body
        .plan
        .entries
        .iter()
        .map(|entry| activity.revalidate(entry))
        .collect()
}

fn collect_deleted_entries(
    document: &PersistedPlan,
    now: SystemTime,
    interrupt_active_build: bool,
) -> Vec<ApplyEntryResult> {
    let mut activity = (!interrupt_active_build).then(|| ApplyActivity::new(document, now));
    let keep_seconds = document
        .body
        .invocation
        .planner_options
        .recent_write_keep_window_seconds;
    document
        .body
        .plan
        .entries
        .iter()
        .map(|entry| delete_entry(entry, activity.as_mut(), keep_seconds, now))
        .collect()
}

fn delete_entry(
    entry: &PersistedPlanEntry,
    activity: Option<&mut ApplyActivity<'_>>,
    keep_seconds: Option<u64>,
    now: SystemTime,
) -> ApplyEntryResult {
    // Decided before the class is looked at, so the class alone selects how an
    // entry is deleted and no entry can reach another class's deletion.
    if let Some(result) = not_planned_for_deletion(entry) {
        return result;
    }
    match entry.artifact_class.as_str() {
        superseded::ARTIFACT_CLASS => superseded::delete_under_cargo_lock(entry),
        "incremental" | "stale_incremental" => {
            delete_cache_entry_under_cargo_lock(entry, activity, keep_seconds, now)
        }
        _ => delete_revalidated_entry(match activity {
            Some(activity) => activity.revalidate(entry),
            None => revalidate_entry(entry),
        }),
    }
}

/// Caches that Cargo rewrites in place are deleted only while holding the
/// profile's Cargo locks, so the snapshot revalidated here is the state removed.
/// Checks that need no lock run first: a redirected path or a target that became
/// active is reported as a stale plan without creating a lock file.
fn delete_cache_entry_under_cargo_lock(
    entry: &PersistedPlanEntry,
    activity: Option<&mut ApplyActivity<'_>>,
    keep_seconds: Option<u64>,
    now: SystemTime,
) -> ApplyEntryResult {
    let path = std::path::Path::new(&entry.snapshot.path);
    if let Err(reason) = crate::path_safety::reject_symlink_ancestors(path) {
        return skipped(
            entry,
            ApplyEntryStatus::SkipStalePlan,
            format!("skip_stale_plan: {reason}"),
        );
    }
    if let Some(result) = activity.and_then(|activity| activity.activity_skip(entry)) {
        return result;
    }
    let Some(profile) = crate::cargo_layout::incremental_cache_profile(path) else {
        return skipped(
            entry,
            ApplyEntryStatus::SkipLocked,
            "no Cargo lock file beside the incremental cache, so a running build cannot be excluded"
                .to_string(),
        );
    };
    match cargo_lock::CargoCacheLock::acquire(profile) {
        Ok(lock) => delete_cache_entry_locked(entry, keep_seconds, now, &lock),
        Err(reason) => skipped(entry, ApplyEntryStatus::SkipLocked, reason),
    }
}

/// Borrowing the lock for the whole of revalidation and deletion means releasing
/// it early does not compile.
fn delete_cache_entry_locked(
    entry: &PersistedPlanEntry,
    keep_seconds: Option<u64>,
    now: SystemTime,
    lock: &cargo_lock::CargoCacheLock,
) -> ApplyEntryResult {
    let path = std::path::Path::new(&entry.snapshot.path);
    if let Some(seconds) = keep_seconds {
        let window = std::time::Duration::from_secs(seconds);
        // A cache whose newest write cannot be read is not known to be old enough.
        let old_enough = crate::inventory::measure_incremental(path).is_ok_and(|(_, newest)| {
            newest.is_some_and(|modified| !is_within_keep_window(modified, window, now))
        });
        if !old_enough {
            return skipped(
                entry,
                ApplyEntryStatus::SkipStalePlan,
                "skip_stale_plan: incremental cache is unreadable or has recent descendant writes"
                    .to_string(),
            );
        }
    }
    // Removing the cache writes the directory that held it.
    let parent_time = path.parent().and_then(DirectoryTime::read);
    let result = delete_revalidated_entry(revalidate_entry(entry));
    if result.status == ApplyEntryStatus::Deleted
        && let Some(parent_time) = parent_time
    {
        parent_time.restore(lock);
    }
    result
}

fn skipped(
    entry: &PersistedPlanEntry,
    status: ApplyEntryStatus,
    reason: String,
) -> ApplyEntryResult {
    ApplyEntryResult::new(
        entry.snapshot.path.clone(),
        entry.action.clone(),
        status,
        entry.snapshot.size_bytes,
        reason,
    )
}

// The fixtures set directory times, which needs Unix.
#[cfg(all(test, unix))]
mod tests {
    use std::fs;
    use std::time::{Duration, UNIX_EPOCH};

    use super::*;
    use crate::{
        ArtifactClass, InventoryOptions, PathKind, PathSnapshot, PersistedPlan, Plan, PlanAction,
        PlanCommandKind, PlanEntry, PlanInput, PlanInvocation, PlannerOptions, PolicyKind,
        SavePlanOptions, ScannerOptions, TargetEvidence, persist_plan,
    };

    const WINDOW: Duration = Duration::from_secs(60);

    /// A saved plan to delete one incremental cache whose every path was last
    /// written at `written_at`, under a keep window of [`WINDOW`].
    fn cache_plan(name: &str, written_at: SystemTime) -> (std::path::PathBuf, PersistedPlan) {
        let root = std::env::temp_dir().canonicalize().unwrap().join(format!(
            "reclaim_cache_age_{name}_{}_{}",
            std::process::id(),
            SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let cache = root.join("target/debug/incremental");
        fs::create_dir_all(cache.join("session")).unwrap();
        fs::write(cache.join("session/cache.bin"), b"abc").unwrap();
        fs::write(root.join("target/debug/.cargo-lock"), b"").unwrap();
        for path in [
            cache.join("session/cache.bin"),
            cache.join("session"),
            cache.clone(),
        ] {
            let file = fs::File::options().read(true).open(path).unwrap();
            file.set_modified(written_at).unwrap();
        }
        let entry = PlanEntry::new(
            PathSnapshot::with_details(&cache, 3, PathKind::Directory, Some(written_at)).unwrap(),
            ArtifactClass::Incremental,
            TargetEvidence::project_context("Cargo.toml").unwrap(),
            PlanAction::Delete,
            "derived intermediate output",
            false,
        )
        .unwrap();
        let planner_options = PlannerOptions {
            recent_write_keep_window: Some(WINDOW),
            ..PlannerOptions::default()
        };
        let document = persist_plan(
            &Plan::new(PlanInput::from_root(&root).unwrap(), vec![entry]),
            SavePlanOptions {
                created_at: UNIX_EPOCH,
                expires_at: written_at + Duration::from_secs(10_000),
                interactive_selection_modified: false,
                invocation: PlanInvocation::new(
                    PlanCommandKind::Plan,
                    PolicyKind::Conservative,
                    &ScannerOptions::default(),
                    &InventoryOptions::default(),
                    &planner_options,
                ),
            },
        )
        .unwrap();
        (root, document)
    }

    // `interrupt_active_build` waives the target-wide activity recheck, leaving the
    // under-lock descendant-age check as the only recent-write protection.
    #[test]
    fn interrupting_builds_still_rechecks_cache_descendant_age_under_the_lock() {
        let written_at = UNIX_EPOCH + Duration::from_secs(1_000);
        let (root, document) = cache_plan("recent", written_at);

        let report =
            execute_immediate_plan_apply(&document, written_at + Duration::from_secs(10), true)
                .unwrap();

        let preserved = root
            .join("target/debug/incremental/session/cache.bin")
            .exists();
        fs::remove_dir_all(&root).unwrap();
        assert_eq!(report.entries[0].status, ApplyEntryStatus::SkipStalePlan);
        assert!(report.entries[0].reason.contains("descendant writes"));
        assert!(preserved);
    }

    // `interrupt_active_build` waives the activity rechecks, never the lock: a
    // build that holds it may be linking the sets the plan calls superseded.
    #[test]
    fn interrupting_builds_still_needs_the_cargo_lock_for_superseded_objects() {
        use fs2::FileExt;
        let now = SystemTime::now();
        let root = std::env::temp_dir().canonicalize().unwrap().join(format!(
            "reclaim_interrupt_objects_{}_{}",
            std::process::id(),
            now.duration_since(UNIX_EPOCH).unwrap().as_nanos()
        ));
        let deps = root.join("target/debug/deps");
        fs::create_dir_all(&deps).unwrap();
        let object = |session: &str| {
            deps.join(format!(
                "app-0123456789abcdef.05f7wqr8ve387sbhs8fweuy8t.{session}.rcgu.o"
            ))
        };
        fs::write(object("sess001"), b"old").unwrap();
        fs::write(object("sess002"), b"new").unwrap();
        fs::File::options()
            .write(true)
            .open(object("sess001"))
            .unwrap()
            .set_modified(now - Duration::from_secs(3600))
            .unwrap();
        fs::write(deps.join("libapp-0123456789abcdef.rlib"), b"sess002").unwrap();
        let lock_path = root.join("target/debug/.cargo-lock");
        fs::write(&lock_path, b"").unwrap();
        let entry = PlanEntry::new(
            PathSnapshot::with_details(&deps, 3, PathKind::Directory, None).unwrap(),
            ArtifactClass::SupersededObjects,
            TargetEvidence::project_context("Cargo.toml").unwrap(),
            PlanAction::Delete,
            "superseded object sets",
            false,
        )
        .unwrap();
        let document = persist_plan(
            &Plan::new(PlanInput::from_root(&root).unwrap(), vec![entry]),
            SavePlanOptions {
                created_at: now,
                expires_at: now + Duration::from_secs(3600),
                interactive_selection_modified: false,
                invocation: PlanInvocation::new(
                    PlanCommandKind::Plan,
                    PolicyKind::Conservative,
                    &ScannerOptions::default(),
                    &InventoryOptions::default(),
                    &PlannerOptions::default(),
                ),
            },
        )
        .unwrap();
        let build = fs::File::options().write(true).open(&lock_path).unwrap();
        FileExt::lock_exclusive(&build).unwrap();

        let during_build = execute_immediate_plan_apply(&document, now, true).unwrap();
        let kept_during_build = object("sess001").exists();
        FileExt::unlock(&build).unwrap();
        let after_build = execute_immediate_plan_apply(&document, now, true).unwrap();
        let removed_after_build = !object("sess001").exists();
        fs::remove_dir_all(&root).unwrap();

        assert_eq!(during_build.entries[0].status, ApplyEntryStatus::SkipLocked);
        assert!(kept_during_build);
        assert_eq!(after_build.entries[0].status, ApplyEntryStatus::Deleted);
        assert!(removed_after_build);
    }

    // Planning protects a write whose age equals the window, so apply must too.
    #[test]
    fn a_cache_written_exactly_one_window_ago_is_still_protected() {
        let written_at = UNIX_EPOCH + Duration::from_secs(1_000);
        for (age, expected) in [
            (WINDOW, ApplyEntryStatus::SkipStalePlan),
            (WINDOW + Duration::from_nanos(1), ApplyEntryStatus::Deleted),
        ] {
            let (root, document) = cache_plan("boundary", written_at);

            let report = execute_immediate_plan_apply(&document, written_at + age, true).unwrap();

            fs::remove_dir_all(&root).unwrap();
            assert_eq!(report.entries[0].status, expected, "age {age:?}");
        }
    }
}
