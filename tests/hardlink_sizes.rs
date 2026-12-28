#![cfg(unix)]

mod common;

use std::error::Error;
use std::fs;
use std::path::PathBuf;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use cargo_reclaim::{
    ApplyEntryStatus, ArtifactClass, InventoryOptions, PathKind, PathSnapshot, PersistedPlan, Plan,
    PlanAction, PlanCommandKind, PlanEntry, PlanInput, PlanInvocation, PlannerOptions, PolicyKind,
    SavePlanOptions, ScannerOptions, TargetEvidence, build_plan_from_roots_with_options,
    execute_persisted_plan_apply, persist_plan, snapshot_path, snapshot_path_parallel,
};

struct Temp(PathBuf);

impl Temp {
    fn new(name: &str) -> Result<Self, Box<dyn Error>> {
        let unique = SystemTime::now().duration_since(UNIX_EPOCH)?.as_nanos();
        let path = common::temp_root()?.join(format!(
            "cargo_reclaim_hardlinks_{name}_{}_{unique}",
            std::process::id()
        ));
        fs::create_dir(&path)?;
        Ok(Self(path))
    }

    /// A target whose 100-byte object is linked from `deps/` and from the
    /// incremental cache, as rustc leaves it, beside a 7-byte cache file.
    fn target_with_shared_object(&self) -> Result<PathBuf, Box<dyn Error>> {
        let target = self.0.join("target");
        let session = target.join("debug/incremental/app-1abc/s-session");
        fs::create_dir_all(&session)?;
        fs::create_dir_all(target.join("debug/deps"))?;
        fs::write(target.join(".rustc_info.json"), "{}")?;
        fs::write(session.join("unit.o"), vec![b'o'; 100])?;
        fs::write(session.join("dep-graph.bin"), b"queries")?;
        fs::hard_link(session.join("unit.o"), target.join("debug/deps/app.unit.o"))?;
        common::leave_cargo_lock(&target.join("debug"))?;
        Ok(target)
    }
}

impl Drop for Temp {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

fn save(plan: &Plan) -> PersistedPlan {
    let now = SystemTime::now();
    persist_plan(
        plan,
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
    .unwrap()
}

#[test]
fn a_target_is_sized_by_its_files_not_its_directory_entries() -> Result<(), Box<dyn Error>> {
    let temp = Temp::new("target_size")?;
    let target = temp.target_with_shared_object()?;
    let metadata_bytes = fs::metadata(target.join(".rustc_info.json"))?.len();
    let expected = 100 + 7 + metadata_bytes;

    let serial = snapshot_path(&target, &InventoryOptions::default())?;
    let parallel = snapshot_path_parallel(&target, &InventoryOptions::default())?;

    assert_eq!(serial.size_bytes, expected);
    assert_eq!(parallel.size_bytes, expected);
    Ok(())
}

#[test]
fn a_target_counts_a_file_that_is_also_linked_from_outside_it() -> Result<(), Box<dyn Error>> {
    let temp = Temp::new("outside_link")?;
    let target = temp.0.join("target");
    fs::create_dir(&target)?;
    fs::write(target.join("app"), vec![b'x'; 100])?;
    fs::hard_link(target.join("app"), temp.0.join("installed-app"))?;

    let snapshot = snapshot_path(&target, &InventoryOptions::default())?;

    assert_eq!(snapshot.size_bytes, 100);
    Ok(())
}

#[test]
fn a_cache_candidate_is_sized_by_what_deleting_it_frees() -> Result<(), Box<dyn Error>> {
    let temp = Temp::new("candidate")?;
    let target = temp.target_with_shared_object()?;

    let plan = build_plan_from_roots_with_options(
        [&target],
        PolicyKind::Conservative,
        &ScannerOptions::default(),
        &InventoryOptions::default(),
        &PlannerOptions::default(),
        SystemTime::now(),
    )?;

    let cache = plan
        .entries
        .iter()
        .find(|entry| entry.artifact_class == ArtifactClass::Incremental)
        .expect("incremental cache is planned");
    assert_eq!(cache.action, PlanAction::Delete);
    // The object survives through its `deps/` link, so only the cache file counts.
    assert_eq!(cache.snapshot.size_bytes, 7);

    let report = execute_persisted_plan_apply(&save(&plan), SystemTime::now())?;

    assert_eq!(report.entries[0].status, ApplyEntryStatus::Deleted);
    assert_eq!(report.entries[0].deleted_bytes, Some(7));
    assert_eq!(report.totals.applied_bytes, 7);
    assert!(target.join("debug/deps/app.unit.o").exists());
    Ok(())
}

#[test]
fn deleting_one_link_of_a_file_reports_no_bytes_freed() -> Result<(), Box<dyn Error>> {
    let temp = Temp::new("one_link")?;
    let timings = temp.0.join("target/cargo-timings");
    fs::create_dir_all(&timings)?;
    let file = timings.join("report.bin");
    fs::write(&file, vec![b'x'; 100])?;
    fs::hard_link(&file, temp.0.join("kept-elsewhere"))?;
    let modified = fs::metadata(&file)?.modified().ok();
    let entry = PlanEntry::new(
        PathSnapshot::with_details(&file, 100, PathKind::File, modified)?,
        ArtifactClass::Timings,
        TargetEvidence::project_context("Cargo.toml")?,
        PlanAction::Delete,
        "timing report",
        false,
    )?;
    let plan = Plan::new(PlanInput::from_root(&temp.0)?, vec![entry]);

    let report = execute_persisted_plan_apply(&save(&plan), SystemTime::now())?;

    assert_eq!(report.entries[0].status, ApplyEntryStatus::Deleted);
    assert_eq!(report.entries[0].deleted_bytes, Some(0));
    assert_eq!(fs::read(temp.0.join("kept-elsewhere"))?.len(), 100);
    Ok(())
}

// The general directory measurement, used for every class but the caches.
#[test]
fn a_directory_candidate_leaves_out_a_file_linked_from_outside_it() -> Result<(), Box<dyn Error>> {
    let temp = Temp::new("directory_candidate")?;
    let target = temp.0.join("target");
    let fingerprints = target.join("debug/.fingerprint");
    fs::create_dir_all(fingerprints.join("app-1abc"))?;
    fs::write(target.join(".rustc_info.json"), "{}")?;
    fs::write(fingerprints.join("app-1abc/invoked.timestamp"), b"stamped")?;
    fs::write(fingerprints.join("app-1abc/shared"), vec![b'x'; 100])?;
    fs::hard_link(
        fingerprints.join("app-1abc/shared"),
        temp.0.join("kept-elsewhere"),
    )?;

    let plan = build_plan_from_roots_with_options(
        [&target],
        PolicyKind::Balanced,
        &ScannerOptions::default(),
        &InventoryOptions {
            deep_directory_measurement: true,
            ..InventoryOptions::default()
        },
        &PlannerOptions::default(),
        SystemTime::now(),
    )?;

    let entry = plan
        .entries
        .iter()
        .find(|entry| entry.snapshot.path == fingerprints)
        .expect("fingerprint directory is planned");
    assert_eq!(entry.action, PlanAction::Delete);
    assert_eq!(entry.snapshot.size_bytes, 7);
    Ok(())
}
