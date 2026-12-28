//! One target that cannot be read, or that changes between planning and saving,
//! must not stop cleanup of the others.
#![cfg(unix)]

mod common;

use std::error::Error;
use std::fs;
use std::os::unix::fs::{PermissionsExt, symlink};
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime};

use cargo_reclaim::{
    ApplyEntryStatus, ArtifactClass, InventoryOptions, PathKind, PathSnapshot, PersistedPlan, Plan,
    PlanAction, PlanCommandKind, PlanEntry, PlanInput, PlanInvocation, PlanSkipReason,
    PlannerOptions, PolicyKind, SavePlanOptions, ScannerOptions, TargetEvidence,
    build_plan_from_roots, execute_persisted_plan_apply, persist_plan,
};

const SUPERSEDED: &str = "app-0123456789abcdef.05f7wqr8ve387sbhs8fweuy8t.sess001.rcgu.o";
const CURRENT: &str = "app-0123456789abcdef.05f7wqr8ve387sbhs8fweuy8t.sess002.rcgu.o";
/// The crate's library, which names the members it was linked from.
const LINKED_OUTPUT: &str = "libapp-0123456789abcdef.rlib";

struct Temp(PathBuf);

impl Temp {
    fn new(name: &str) -> Result<Self, Box<dyn Error>> {
        let unique = SystemTime::now()
            .duration_since(SystemTime::UNIX_EPOCH)?
            .as_nanos();
        let path = common::temp_root()?.join(format!(
            "cargo_reclaim_unreadable_{name}_{}_{unique}",
            std::process::id()
        ));
        fs::create_dir(&path)?;
        Ok(Self(path))
    }

    /// A project with an incremental cache, one superseded object set and the
    /// library linked from the current set, in a profile Cargo has built.
    fn project(&self, name: &str) -> Result<PathBuf, Box<dyn Error>> {
        let project = self.0.join(name);
        let profile = project.join("target/debug");
        fs::create_dir_all(profile.join("incremental/session"))?;
        fs::create_dir_all(profile.join("deps"))?;
        fs::write(project.join("Cargo.toml"), "[package]\nname = \"app\"\n")?;
        fs::write(project.join("target/.rustc_info.json"), "{}")?;
        fs::write(profile.join("incremental/session/cache"), b"cache")?;
        fs::write(profile.join("deps").join(SUPERSEDED), b"old")?;
        fs::write(profile.join("deps").join(CURRENT), b"new")?;
        fs::write(profile.join("deps").join(LINKED_OUTPUT), CURRENT)?;
        let earlier = SystemTime::now() - Duration::from_secs(3600);
        fs::File::options()
            .write(true)
            .open(profile.join("deps").join(SUPERSEDED))?
            .set_modified(earlier)?;
        common::leave_cargo_lock(&profile)?;
        Ok(project)
    }
}

impl Drop for Temp {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

fn plan(roots: &[&PathBuf], policy: PolicyKind) -> Result<Plan, Box<dyn Error>> {
    Ok(build_plan_from_roots(
        roots.iter().copied(),
        policy,
        &ScannerOptions::default(),
        &InventoryOptions::default(),
    )?)
}

fn save(plan: &Plan, policy: PolicyKind) -> Result<PersistedPlan, Box<dyn Error>> {
    let now = SystemTime::now();
    Ok(persist_plan(
        plan,
        SavePlanOptions {
            created_at: now,
            expires_at: now + Duration::from_secs(3600),
            interactive_selection_modified: false,
            invocation: PlanInvocation::new(
                PlanCommandKind::Plan,
                policy,
                &ScannerOptions::default(),
                &InventoryOptions::default(),
                &PlannerOptions::default(),
            ),
        },
    )?)
}

fn status_of(report: &cargo_reclaim::ApplyReport, path: &Path) -> ApplyEntryStatus {
    report
        .entries
        .iter()
        .find(|entry| Path::new(&entry.path) == path)
        .unwrap_or_else(|| panic!("no entry for {}", path.display()))
        .status
}

fn action_of(plan: &Plan, path: &Path) -> PlanAction {
    plan.entries
        .iter()
        .find(|entry| entry.snapshot.path == path)
        .unwrap_or_else(|| panic!("no entry for {}", path.display()))
        .action
        .clone()
}

// Planning, saving and apply each measure a cache. All three must accept a link
// inside it, or the failure only moves from one step to the next.
#[test]
fn a_symlink_inside_a_cache_does_not_stop_plan_save_or_apply() -> Result<(), Box<dyn Error>> {
    for policy in [PolicyKind::Conservative, PolicyKind::Balanced] {
        let temp = Temp::new("nested_symlink")?;
        let linked = temp.project("linked")?;
        let healthy = temp.project("healthy")?;
        let outside = temp.0.join("outside");
        fs::create_dir(&outside)?;
        fs::write(outside.join("kept"), b"kept")?;
        let linked_cache = linked.join("target/debug/incremental");
        let healthy_cache = healthy.join("target/debug/incremental");
        symlink(&outside, linked_cache.join("session/link"))?;

        let plan = plan(&[&linked, &healthy], policy)?;
        assert_eq!(action_of(&plan, &linked_cache), PlanAction::Delete);
        assert_eq!(action_of(&plan, &healthy_cache), PlanAction::Delete);

        let report = execute_persisted_plan_apply(&save(&plan, policy)?, SystemTime::now())?;

        assert_eq!(
            status_of(&report, &linked_cache),
            ApplyEntryStatus::Deleted,
            "{policy:?}"
        );
        assert_eq!(
            status_of(&report, &healthy_cache),
            ApplyEntryStatus::Deleted,
            "{policy:?}"
        );
        assert!(!linked_cache.exists());
        assert!(!healthy_cache.exists());
        assert_eq!(fs::read(outside.join("kept"))?, b"kept");
    }
    Ok(())
}

#[test]
fn a_target_that_cannot_be_read_is_skipped_and_the_others_are_planned() -> Result<(), Box<dyn Error>>
{
    for policy in [PolicyKind::Conservative, PolicyKind::Balanced] {
        let temp = Temp::new("unreadable")?;
        let unreadable = temp.project("unreadable")?;
        let healthy = temp.project("healthy")?;
        let locked_out = unreadable.join("target/debug/deps");

        fs::set_permissions(&locked_out, fs::Permissions::from_mode(0o000))?;
        let plan = plan(&[&unreadable, &healthy], policy);
        fs::set_permissions(&locked_out, fs::Permissions::from_mode(0o755))?;

        let plan = plan?;
        assert!(
            plan.skipped_paths
                .iter()
                .any(|skip| skip.reason == PlanSkipReason::ReadError
                    && skip.path.starts_with(&unreadable)),
            "{policy:?}: {:?}",
            plan.skipped_paths
        );
        assert_eq!(
            action_of(&plan, &healthy.join("target/debug/incremental")),
            PlanAction::Delete,
            "{policy:?}"
        );
        assert_eq!(
            action_of(&plan, &healthy.join("target/debug/deps")),
            PlanAction::Delete,
            "{policy:?}"
        );
    }
    Ok(())
}

// A build can remove a planned path before the plan is saved. The save must
// succeed for the other entries, and the entry saved without a fingerprint must
// stay undeletable even when the path comes back looking the same.
#[test]
fn a_directory_that_vanishes_before_saving_is_saved_but_never_deleted() -> Result<(), Box<dyn Error>>
{
    let temp = Temp::new("vanished")?;
    let rebuilt = temp.project("rebuilt")?;
    let healthy = temp.project("healthy")?;
    let profile = rebuilt.join("target/debug");
    let cache = profile.join("incremental");
    let objects = profile.join("deps");
    let plan = plan(&[&rebuilt, &healthy], PolicyKind::Conservative)?;
    assert_eq!(action_of(&plan, &cache), PlanAction::Delete);
    assert_eq!(action_of(&plan, &objects), PlanAction::Delete);
    let cache_time = fs::metadata(&cache)?.modified()?;

    fs::remove_dir_all(&cache)?;
    fs::remove_dir_all(&objects)?;
    let document = save(&plan, PolicyKind::Conservative)?;

    for entry in &document.body.plan.entries {
        let vanished = Path::new(&entry.snapshot.path).starts_with(&profile);
        assert_eq!(
            entry.snapshot.content_fingerprint.is_none(),
            vanished,
            "{entry:?}"
        );
    }

    // The same paths come back with the recorded kind, size and time.
    fs::create_dir_all(cache.join("session"))?;
    fs::write(cache.join("session/cache"), b"cache")?;
    fs::create_dir(&objects)?;
    fs::write(objects.join(SUPERSEDED), b"old")?;
    fs::write(objects.join(CURRENT), b"new")?;
    fs::File::open(&cache)?.set_modified(cache_time)?;

    let report = execute_persisted_plan_apply(&document, SystemTime::now())?;

    for path in [&cache, &objects] {
        let entry = report
            .entries
            .iter()
            .find(|entry| Path::new(&entry.path) == path.as_path())
            .expect("entry is reported");
        assert_eq!(entry.status, ApplyEntryStatus::SkipStalePlan, "{entry:?}");
        assert!(entry.reason.contains("fingerprint is missing"), "{entry:?}");
    }
    assert!(cache.join("session/cache").exists());
    assert!(objects.join(SUPERSEDED).exists());
    for path in ["target/debug/incremental", "target/debug/deps"] {
        assert_eq!(
            status_of(&report, &healthy.join(path)),
            ApplyEntryStatus::Deleted
        );
    }
    Ok(())
}

// The same holds for an entry that is a single file.
// Only a path that is gone is saved without a fingerprint. Any other failure
// to read what the plan would delete still stops the save.
#[test]
fn a_cache_that_cannot_be_read_when_saving_still_fails_the_save() -> Result<(), Box<dyn Error>> {
    use std::os::unix::fs::PermissionsExt;
    let temp = Temp::new("unreadable_at_save")?;
    let project = temp.project("app")?;
    let session = project.join("target/debug/incremental/session");
    let plan = plan(&[&project], PolicyKind::Conservative)?;
    fs::set_permissions(&session, fs::Permissions::from_mode(0o000))?;
    if fs::read_dir(&session).is_ok() {
        // Running as root: permissions do not make the directory unreadable.
        return Ok(());
    }

    let saved = save(&plan, PolicyKind::Conservative);
    fs::set_permissions(&session, fs::Permissions::from_mode(0o755))?;

    assert!(saved.is_err());
    Ok(())
}

#[test]
fn a_file_that_vanishes_before_saving_is_saved_but_never_deleted() -> Result<(), Box<dyn Error>> {
    let temp = Temp::new("vanished_file")?;
    let project = temp.project("app")?;
    let file = project.join("target/debug/incremental/session/cache");
    let written = fs::metadata(&file)?.modified()?;
    // No inventory offers a fingerprinted file here, so the entry is built directly.
    let entry = PlanEntry::new(
        PathSnapshot::with_details(&file, 5, PathKind::File, Some(written))?,
        ArtifactClass::Incremental,
        TargetEvidence::project_context(project.join("Cargo.toml"))?,
        PlanAction::Delete,
        "derived intermediate output",
        false,
    )?;
    let plan = Plan::new(PlanInput::from_root(&project)?, vec![entry]);

    fs::remove_file(&file)?;
    let document = save(&plan, PolicyKind::Balanced)?;
    fs::write(&file, b"cache")?;
    fs::File::options()
        .write(true)
        .open(&file)?
        .set_modified(written)?;

    let report = execute_persisted_plan_apply(&document, SystemTime::now())?;

    let entry = report
        .entries
        .iter()
        .find(|entry| Path::new(&entry.path) == file)
        .expect("entry is reported");
    assert_eq!(entry.status, ApplyEntryStatus::SkipStalePlan, "{entry:?}");
    assert!(entry.reason.contains("fingerprint is missing"), "{entry:?}");
    assert!(file.exists());
    Ok(())
}
