mod common;

use std::error::Error;
use std::fs;
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use cargo_reclaim::{
    ApplyEntryStatus, ArtifactClass, InventoryOptions, PathKind, PathSnapshot, PersistedPlan, Plan,
    PlanAction, PlanCommandKind, PlanEntry, PlanInput, PlanInvocation, PlannerOptions, PolicyKind,
    SavePlanOptions, ScannerOptions, TargetEvidence, WholeTargetMode,
    build_plan_from_roots_with_options, execute_persisted_plan_apply, persist_plan,
};

const UNIT: &str = "0123456789abcdef";

/// A project built with Cargo's unit layout: a compiled dependency and a build
/// script execution, each in `build/<package>/<unit hash>/`.
struct Project(PathBuf);

impl Project {
    fn new(name: &str) -> Result<Self, Box<dyn Error>> {
        let unique = SystemTime::now().duration_since(UNIX_EPOCH)?.as_nanos();
        let root = common::temp_root()?.join(format!(
            "cargo_reclaim_units_{name}_{}_{unique}",
            std::process::id()
        ));
        let project = Self(root);
        let serde = project.target().join("debug/build/serde");
        fs::create_dir_all(serde.join(UNIT).join("out"))?;
        fs::create_dir_all(serde.join(UNIT).join("fingerprint"))?;
        fs::create_dir_all(serde.join("fedcba9876543210/run"))?;
        fs::write(project.0.join("Cargo.toml"), "[package]\nname = \"app\"\n")?;
        fs::write(project.target().join(".rustc_info.json"), "{}")?;
        common::leave_cargo_lock(&project.target().join("debug"))?;
        fs::write(project.compiled_dependency(), b"compiled dependency")?;
        fs::write(
            serde.join("fedcba9876543210/run/stdout"),
            b"cargo:rustc-cfg=x",
        )?;
        Ok(project)
    }

    fn target(&self) -> PathBuf {
        self.0.join("target")
    }

    fn package_dir(&self) -> PathBuf {
        self.target().join("debug/build/serde")
    }

    fn compiled_dependency(&self) -> PathBuf {
        self.package_dir()
            .join(UNIT)
            .join(format!("out/libserde-{UNIT}.rlib"))
    }

    fn plan(&self, policy: PolicyKind, options: &PlannerOptions) -> Plan {
        build_plan_from_roots_with_options(
            [&self.0],
            policy,
            &ScannerOptions::default(),
            &InventoryOptions::default(),
            options,
            SystemTime::now(),
        )
        .unwrap()
    }
}

impl Drop for Project {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

fn entry_for<'a>(plan: &'a Plan, path: &Path) -> &'a PlanEntry {
    plan.entries
        .iter()
        .find(|entry| entry.snapshot.path == path)
        .unwrap_or_else(|| panic!("no plan entry for {}", path.display()))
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
                PolicyKind::Aggressive,
                &ScannerOptions::default(),
                &InventoryOptions::default(),
                &PlannerOptions::default(),
            ),
        },
    )
    .unwrap()
}

fn deletion_plan_for(path: &Path, class: ArtifactClass) -> PersistedPlan {
    let entry = PlanEntry::new(
        PathSnapshot::with_details(path, 0, PathKind::Directory, None).unwrap(),
        class,
        TargetEvidence::strong_marker(".rustc_info.json").unwrap(),
        PlanAction::Delete,
        "selected for deletion",
        false,
    )
    .unwrap();
    save(&Plan::new(PlanInput::from_root(path).unwrap(), vec![entry]))
}

#[test]
fn no_deleting_policy_plans_compiled_units_for_deletion() -> Result<(), Box<dyn Error>> {
    let project = Project::new("policies")?;
    for policy in [
        PolicyKind::Balanced,
        PolicyKind::Aggressive,
        PolicyKind::Sweep,
        PolicyKind::Custom,
    ] {
        let plan = project.plan(policy, &PlannerOptions::default());

        let units = entry_for(&plan, &project.package_dir());
        assert_eq!(
            units.artifact_class,
            ArtifactClass::BuildUnits,
            "{policy:?}"
        );
        assert_eq!(units.action, PlanAction::Preserve, "{policy:?}");
        // The policy table agrees with the planner, for callers that ask it.
        assert!(
            policy.is_protected_output(ArtifactClass::BuildUnits),
            "{policy:?}"
        );
        assert!(
            plan.entries
                .iter()
                .filter(|entry| entry
                    .snapshot
                    .path
                    .starts_with(project.target().join("debug/build")))
                .all(|entry| entry.action != PlanAction::Delete),
            "{policy:?}"
        );
    }
    Ok(())
}

#[test]
fn old_layout_build_script_output_stays_removable() -> Result<(), Box<dyn Error>> {
    let project = Project::new("old_layout")?;
    let bucket = project.target().join(format!("debug/build/libc-{UNIT}"));
    fs::create_dir_all(bucket.join("out"))?;
    fs::write(bucket.join("output"), b"cargo:rustc-cfg=libc_align")?;

    let plan = project.plan(PolicyKind::Balanced, &PlannerOptions::default());

    let entry = entry_for(&plan, &bucket);
    assert_eq!(entry.artifact_class, ArtifactClass::BuildScripts);
    assert_eq!(entry.action, PlanAction::Delete);
    Ok(())
}

#[test]
fn apply_refuses_a_unit_directory_however_the_entry_was_selected() -> Result<(), Box<dyn Error>> {
    let project = Project::new("apply_guard")?;
    // A plan saved before the layout was recognised, and one edited to select
    // the preserved entry.
    for class in [ArtifactClass::BuildScripts, ArtifactClass::BuildUnits] {
        let document = deletion_plan_for(&project.package_dir(), class);

        let report = execute_persisted_plan_apply(&document, SystemTime::now())?;

        assert_eq!(
            report.entries[0].status,
            ApplyEntryStatus::SkipStalePlan,
            "{class:?}: {:?}",
            report.entries[0]
        );
        assert!(project.compiled_dependency().exists(), "{class:?}");
    }
    Ok(())
}

#[test]
fn deliberate_whole_target_deletion_is_not_blocked() -> Result<(), Box<dyn Error>> {
    let project = Project::new("whole_target")?;
    let options = PlannerOptions {
        whole_target_mode: WholeTargetMode::DeleteConfirmed,
        ..PlannerOptions::default()
    };

    let plan = project.plan(PolicyKind::Aggressive, &options);

    let target = project.target();
    let whole = entry_for(&plan, &target);
    assert_eq!(whole.artifact_class, ArtifactClass::WholeTarget);
    assert_eq!(whole.action, PlanAction::Delete);
    let report = execute_persisted_plan_apply(&save(&plan), SystemTime::now())?;
    assert_eq!(report.entries[0].status, ApplyEntryStatus::Deleted);
    assert!(!target.exists());
    Ok(())
}

#[cfg(unix)]
#[test]
fn superseded_objects_inside_a_preserved_unit_are_still_planned() -> Result<(), Box<dyn Error>> {
    let project = Project::new("with_objects")?;
    let out = project.package_dir().join(UNIT).join("out");
    for (session, compiled_at) in [("sess001", 100), ("sess002", 200)] {
        let object = out.join(format!(
            "serde-{UNIT}.05f7wqr8ve387sbhs8fweuy8t.{session}.rcgu.o"
        ));
        fs::write(&object, b"object")?;
        fs::File::options()
            .write(true)
            .open(&object)?
            .set_modified(UNIX_EPOCH + Duration::from_secs(compiled_at))?;
    }

    let plan = project.plan(PolicyKind::Balanced, &PlannerOptions::default());

    assert_eq!(
        entry_for(&plan, &project.package_dir()).action,
        PlanAction::Preserve
    );
    let group = entry_for(&plan, &out);
    assert_eq!(group.artifact_class, ArtifactClass::SupersededObjects);
    assert_eq!(group.action, PlanAction::Delete);
    Ok(())
}

// A directory that cannot be listed cannot be shown to hold only build-script
// output, so it is treated as holding compiled units.
#[cfg(unix)]
#[test]
fn an_unreadable_package_directory_is_never_planned_or_applied_as_build_scripts()
-> Result<(), Box<dyn Error>> {
    use std::os::unix::fs::PermissionsExt;
    let project = Project::new("unreadable_package")?;
    let package = project.package_dir();
    let lock = |mode| fs::set_permissions(&package, fs::Permissions::from_mode(mode));
    lock(0o000)?;
    if fs::read_dir(&package).is_ok() {
        // Running as root: permissions do not make the directory unreadable.
        return Ok(());
    }

    let plan = build_plan_from_roots_with_options(
        [&project.0],
        PolicyKind::Aggressive,
        &ScannerOptions::default(),
        &InventoryOptions::default(),
        &PlannerOptions::default(),
        SystemTime::now(),
    );
    let report = execute_persisted_plan_apply(
        &deletion_plan_for(&package, ArtifactClass::BuildScripts),
        SystemTime::now(),
    );
    lock(0o755)?;

    let plan = plan?;
    assert!(
        plan.entries
            .iter()
            .filter(|entry| entry.snapshot.path.starts_with(&package))
            .all(|entry| entry.action != PlanAction::Delete),
        "{:?}",
        plan.entries
    );
    let report = report?;
    assert_eq!(
        report.entries[0].status,
        ApplyEntryStatus::SkipStalePlan,
        "{:?}",
        report.entries[0]
    );
    assert!(project.compiled_dependency().exists());
    Ok(())
}
