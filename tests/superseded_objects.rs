#![cfg(unix)]

mod common;

use std::error::Error;
use std::fs;
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use cargo_reclaim::{
    ActiveObservation, ApplyEntryStatus, ArtifactClass, CargoTool, InventoryOptions,
    ObservedCargoProcess, PersistedPlan, Plan, PlanAction, PlanCommandKind, PlanEntry, PlanId,
    PlanInvocation, PlannerOptions, PolicyKind, SavePlanOptions, ScannerOptions,
    build_plan_from_roots_with_active_observation, execute_persisted_plan_apply, persist_plan,
    validate_persisted_plan_for_apply,
};

const STEM: &str = "app-0123456789abcdef";
const UNIT_A: &str = "05f7wqr8ve387sbhs8fweuy8t";
const UNIT_B: &str = "0ahl607vmwrojtll2x0zqg6p3";
const UNIT_C: &str = "0b6oduiiiw0pdwvlwzlngal3a";
const LINKED_OUTPUT: &str = "libapp-0123456789abcdef.rlib";
const OLD_LAYOUT: &str = "debug/deps";
const UNIT_LAYOUT: &str = "debug/build/app/0123456789abcdef/out";

/// A project whose target holds one crate's object sets in `object_dir`.
struct Project {
    root: PathBuf,
    objects: PathBuf,
}

impl Project {
    fn new(name: &str, object_dir: &str) -> Result<Self, Box<dyn Error>> {
        let unique = SystemTime::now().duration_since(UNIX_EPOCH)?.as_nanos();
        let root = common::temp_root()?.join(format!(
            "cargo_reclaim_superseded_{name}_{}_{unique}",
            std::process::id()
        ));
        let objects = root.join("target").join(object_dir);
        fs::create_dir_all(&objects)?;
        fs::write(root.join("Cargo.toml"), "[package]\nname = \"app\"\n")?;
        fs::write(root.join("target/.rustc_info.json"), "{}")?;
        // The profile is what comes before the object directory's own path.
        let profile = ["/deps", "/build/"]
            .iter()
            .find_map(|part| object_dir.split_once(part))
            .map_or(object_dir, |(profile, _)| profile);
        common::leave_cargo_lock(&root.join("target").join(profile))?;
        Ok(Self { root, objects })
    }

    fn target(&self) -> PathBuf {
        self.root.join("target")
    }

    fn profile(&self) -> PathBuf {
        self.target().join("debug")
    }

    fn object(&self, unit: &str, session: &str) -> PathBuf {
        self.objects.join(format!("{STEM}.{unit}.{session}.rcgu.o"))
    }

    fn compile(&self, unit: &str, session: &str, bytes: usize, compiled_at: u64) {
        let path = self.object(unit, session);
        fs::write(&path, vec![b'o'; bytes]).unwrap();
        fs::File::options()
            .write(true)
            .open(&path)
            .unwrap()
            .set_modified(UNIX_EPOCH + Duration::from_secs(compiled_at))
            .unwrap();
    }

    fn reuse(&self, unit: &str, earlier: &str, session: &str) {
        fs::hard_link(self.object(unit, earlier), self.object(unit, session)).unwrap();
    }

    /// The crate's library, linked from `session`. An rlib names its members.
    fn link(&self, session: &str) {
        let members =
            format!("{STEM}.{UNIT_A}.{session}.rcgu.o/\n{STEM}.{UNIT_B}.{session}.rcgu.o/\n");
        fs::write(self.objects.join(LINKED_OUTPUT), members).unwrap();
    }

    /// Two sessions: the second recompiled UNIT_B (30 bytes), reused UNIT_A
    /// and linked the library.
    fn with_one_superseded_set(self) -> Self {
        self.compile(UNIT_A, "sess001", 10, 100);
        self.compile(UNIT_B, "sess001", 20, 100);
        self.reuse(UNIT_A, "sess001", "sess002");
        self.compile(UNIT_B, "sess002", 30, 200);
        self.link("sess002");
        self
    }

    fn plan(&self, policy: PolicyKind, observation: &ActiveObservation) -> Plan {
        self.plan_at(policy, observation, SystemTime::now())
    }

    fn plan_at(
        &self,
        policy: PolicyKind,
        observation: &ActiveObservation,
        now: SystemTime,
    ) -> Plan {
        let options = PlannerOptions {
            recent_write_keep_window: Some(Duration::from_secs(48 * 3600)),
            ..PlannerOptions::default()
        };
        build_plan_from_roots_with_active_observation(
            [&self.root],
            policy,
            &ScannerOptions::default(),
            &InventoryOptions::default(),
            &options,
            observation,
            now,
        )
        .unwrap()
    }

    fn saved_plan(&self) -> PersistedPlan {
        save(&self.plan(
            PolicyKind::Conservative,
            &ActiveObservation::not_attempted(),
        ))
    }
}

impl Drop for Project {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.root);
    }
}

fn save(plan: &Plan) -> PersistedPlan {
    save_at(plan, SystemTime::now())
}

fn save_at(plan: &Plan, now: SystemTime) -> PersistedPlan {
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
                &PlannerOptions {
                    recent_write_keep_window: Some(Duration::from_secs(48 * 3600)),
                    ..PlannerOptions::default()
                },
            ),
        },
    )
    .unwrap()
}

/// Give every directory under `path` the time `modified`.
fn age(path: &Path, modified: SystemTime) {
    if path.is_dir() {
        for entry in fs::read_dir(path).unwrap() {
            age(&entry.unwrap().path(), modified);
        }
        fs::File::open(path)
            .unwrap()
            .set_modified(modified)
            .unwrap();
    }
}

fn superseded_entries(plan: &Plan) -> Vec<&PlanEntry> {
    plan.entries
        .iter()
        .filter(|entry| entry.artifact_class == ArtifactClass::SupersededObjects)
        .collect()
}

/// Every file left in an object directory, the linked library included.
fn remaining_files(directory: &Path) -> Vec<String> {
    let mut names: Vec<String> = fs::read_dir(directory)
        .unwrap()
        .map(|entry| entry.unwrap().file_name().into_string().unwrap())
        .collect();
    names.sort();
    names
}

#[test]
fn both_layouts_plan_one_group_per_directory_sized_by_what_deletion_frees() {
    for layout in [
        OLD_LAYOUT,
        UNIT_LAYOUT,
        "aarch64-apple-darwin/release/deps",
        "aarch64-apple-darwin/release/build/app/0123456789abcdef/out",
    ] {
        let project = Project::new("layouts", layout)
            .unwrap()
            .with_one_superseded_set();

        let plan = project.plan(
            PolicyKind::Conservative,
            &ActiveObservation::not_attempted(),
        );

        let entries = superseded_entries(&plan);
        assert_eq!(entries.len(), 1, "{layout}");
        assert_eq!(entries[0].snapshot.path, project.objects, "{layout}");
        assert_eq!(entries[0].action, PlanAction::Delete, "{layout}");
        // UNIT_A's inode is still linked from the current set.
        assert_eq!(entries[0].snapshot.size_bytes, 20, "{layout}");
    }
}

#[test]
fn an_actively_built_target_still_plans_superseded_objects_but_not_its_cache() {
    let project = Project::new("active", OLD_LAYOUT)
        .unwrap()
        .with_one_superseded_set();
    let cache = project.profile().join("incremental/app-1abc/s-session");
    fs::create_dir_all(&cache).unwrap();
    fs::write(cache.join("dep-graph.bin"), b"cache").unwrap();
    let building = ActiveObservation::complete([
        ObservedCargoProcess::new(CargoTool::Cargo).with_cwd(&project.root)
    ]);

    let plan = project.plan(PolicyKind::Conservative, &building);

    assert_eq!(superseded_entries(&plan)[0].action, PlanAction::Delete);
    let incremental = plan
        .entries
        .iter()
        .find(|entry| entry.artifact_class == ArtifactClass::Incremental)
        .expect("incremental cache is inventoried");
    assert_eq!(incremental.action, PlanAction::SkipActive);
}

#[test]
fn observe_policy_reports_superseded_objects_without_planning_deletion() {
    let project = Project::new("observe", OLD_LAYOUT)
        .unwrap()
        .with_one_superseded_set();
    let plan = project.plan(PolicyKind::Observe, &ActiveObservation::not_attempted());
    assert_eq!(superseded_entries(&plan)[0].action, PlanAction::Preserve);
}

#[test]
fn apply_removes_exactly_the_superseded_set_in_both_layouts() {
    for layout in [OLD_LAYOUT, UNIT_LAYOUT] {
        let project = Project::new("apply", layout)
            .unwrap()
            .with_one_superseded_set();
        let bystander = "tokio-0123456789abcdef.tokio.4b2e2af2ff08d7dc-cgu.08.rcgu.o";
        fs::write(project.objects.join(bystander), b"keep").unwrap();
        let document = project.saved_plan();

        let report = execute_persisted_plan_apply(&document, SystemTime::now()).unwrap();

        let entry = report
            .entries
            .iter()
            .find(|entry| entry.path == project.objects.to_string_lossy())
            .expect("group entry is reported");
        assert_eq!(
            entry.status,
            ApplyEntryStatus::Deleted,
            "{layout}: {entry:?}"
        );
        assert_eq!(entry.deleted_bytes, Some(20), "{layout}");
        let mut expected = vec![
            project.object(UNIT_A, "sess002"),
            project.object(UNIT_B, "sess002"),
        ]
        .into_iter()
        .map(|path| path.file_name().unwrap().to_str().unwrap().to_owned())
        .chain([bystander.to_owned(), LINKED_OUTPUT.to_owned()])
        .collect::<Vec<_>>();
        expected.sort();
        assert_eq!(remaining_files(&project.objects), expected, "{layout}");
        // Either lock file identifies the profile, and apply then takes both.
        assert!(project.profile().join(".cargo-build-lock").is_file());
    }
}

// Removing objects writes directory times, which the cache's recent-write check
// reads as a build unless they are put back. One apply must reclaim both from
// an idle target either way, so a target's cache comes before its object groups.
#[test]
fn one_apply_reclaims_an_idle_cache_and_the_superseded_objects_beside_it() {
    for layout in [OLD_LAYOUT, UNIT_LAYOUT] {
        let project = Project::new("idle_cache", layout)
            .unwrap()
            .with_one_superseded_set();
        let cache = project.profile().join("incremental");
        fs::create_dir_all(cache.join("session")).unwrap();
        let idle_since = SystemTime::now() - Duration::from_secs(72 * 3600);
        for file in [
            project.target().join(".rustc_info.json"),
            project.profile().join(".cargo-lock"),
            project.objects.join(LINKED_OUTPUT),
        ] {
            fs::File::open(file)
                .unwrap()
                .set_modified(idle_since)
                .unwrap();
        }
        age(&project.target(), idle_since);

        let report =
            execute_persisted_plan_apply(&project.saved_plan(), SystemTime::now()).unwrap();

        let deleted = report
            .entries
            .iter()
            .filter(|entry| entry.status == ApplyEntryStatus::Deleted)
            .map(|entry| PathBuf::from(&entry.path))
            .collect::<Vec<_>>();
        assert_eq!(deleted, [cache, project.objects.clone()], "{layout}");
    }
}

// Removing objects and creating the second lock file both write directories.
// Left as they fall, those times read as a build, and the cache beside the
// objects stays protected for a whole keep window after the cleanup.
#[test]
fn cleaning_a_target_does_not_protect_its_cache_from_the_next_run() {
    const HOUR: Duration = Duration::from_secs(3600);
    for layout in [OLD_LAYOUT, UNIT_LAYOUT] {
        let project = Project::new("two_runs", layout)
            .unwrap()
            .with_one_superseded_set();
        let cache = project.profile().join("incremental");
        fs::create_dir_all(cache.join("session")).unwrap();
        fs::write(cache.join("session/dep-graph.bin"), b"cache").unwrap();
        // Last built 47 hours ago: one hour inside the 48 hour keep window.
        let first_run = SystemTime::now();
        let built = first_run - 47 * HOUR;
        for file in [
            project.target().join(".rustc_info.json"),
            project.profile().join(".cargo-lock"),
            project.objects.join(LINKED_OUTPUT),
            cache.join("session/dep-graph.bin"),
        ] {
            fs::File::open(file).unwrap().set_modified(built).unwrap();
        }
        age(&project.target(), built);
        let idle = ActiveObservation::not_attempted();
        let status_of = |report: &cargo_reclaim::ApplyReport, path: &Path| {
            report
                .entries
                .iter()
                .find(|entry| Path::new(&entry.path) == path)
                .map(|entry| entry.status)
        };

        let first = save_at(
            &project.plan_at(PolicyKind::Conservative, &idle, first_run),
            first_run,
        );
        let first = execute_persisted_plan_apply(&first, first_run).unwrap();

        assert_eq!(
            status_of(&first, &project.objects),
            Some(ApplyEntryStatus::Deleted),
            "{layout}"
        );
        assert_ne!(
            status_of(&first, &cache),
            Some(ApplyEntryStatus::Deleted),
            "{layout}"
        );
        assert!(project.profile().join(".cargo-build-lock").is_file());

        let second_run = first_run + 2 * HOUR;
        let second = save_at(
            &project.plan_at(PolicyKind::Conservative, &idle, second_run),
            second_run,
        );
        let second = execute_persisted_plan_apply(&second, second_run).unwrap();

        assert_eq!(
            status_of(&second, &cache),
            Some(ApplyEntryStatus::Deleted),
            "{layout}: {:?}",
            second.entries
        );
    }
}

#[test]
fn apply_keeps_a_current_set_that_dropped_its_newest_unit() {
    let project = Project::new("hazard", UNIT_LAYOUT).unwrap();
    project.compile(UNIT_A, "sess001", 10, 100);
    project.compile(UNIT_B, "sess001", 20, 100);
    project.reuse(UNIT_A, "sess001", "sess002");
    project.compile(UNIT_B, "sess002", 30, 200);
    project.compile(UNIT_C, "sess002", 40, 300);
    // The current session reused everything and no longer has UNIT_C, so its
    // newest object (200) is older than the previous session's (300).
    project.reuse(UNIT_A, "sess002", "sess003");
    project.reuse(UNIT_B, "sess002", "sess003");
    project.link("sess003");

    execute_persisted_plan_apply(&project.saved_plan(), SystemTime::now()).unwrap();

    assert!(project.object(UNIT_A, "sess003").exists());
    assert!(project.object(UNIT_B, "sess003").exists());
    assert!(!project.object(UNIT_A, "sess001").exists());
    assert!(!project.object(UNIT_B, "sess001").exists());
}

#[test]
fn a_busy_cargo_profile_is_skipped_until_its_lock_is_released() {
    use fs2::FileExt;
    for layout in [OLD_LAYOUT, UNIT_LAYOUT] {
        let project = Project::new("locked", layout)
            .unwrap()
            .with_one_superseded_set();
        let document = project.saved_plan();
        let lock = fs::OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .open(project.profile().join(".cargo-lock"))
            .unwrap();
        FileExt::lock_exclusive(&lock).unwrap();

        let blocked = execute_persisted_plan_apply(&document, SystemTime::now()).unwrap();

        assert_eq!(blocked.entries[0].status, ApplyEntryStatus::SkipLocked);
        assert!(project.object(UNIT_B, "sess001").exists(), "{layout}");

        FileExt::unlock(&lock).unwrap();
        let released = execute_persisted_plan_apply(&document, SystemTime::now()).unwrap();

        assert_eq!(released.entries[0].status, ApplyEntryStatus::Deleted);
        assert!(!project.object(UNIT_B, "sess001").exists(), "{layout}");
    }
}

// Cargo 1.97 and later with a separate `build.build-dir` leave only
// `.cargo-build-lock` beside the objects, and hold it while they build.
#[test]
fn a_build_holding_only_the_build_lock_is_skipped_until_it_finishes() {
    use fs2::FileExt;
    for layout in [OLD_LAYOUT, UNIT_LAYOUT] {
        let project = Project::new("build_lock", layout)
            .unwrap()
            .with_one_superseded_set();
        fs::remove_file(project.profile().join(".cargo-lock")).unwrap();
        let build_lock = fs::File::create(project.profile().join(".cargo-build-lock")).unwrap();
        FileExt::lock_exclusive(&build_lock).unwrap();
        let document = project.saved_plan();

        let blocked = execute_persisted_plan_apply(&document, SystemTime::now()).unwrap();

        assert_eq!(blocked.entries[0].status, ApplyEntryStatus::SkipLocked);
        assert!(blocked.entries[0].reason.contains("busy"), "{layout}");
        assert_eq!(remaining_files(&project.objects).len(), 5, "{layout}");

        FileExt::unlock(&build_lock).unwrap();
        let released = execute_persisted_plan_apply(&document, SystemTime::now()).unwrap();

        assert_eq!(released.entries[0].status, ApplyEntryStatus::Deleted);
        assert!(!project.object(UNIT_B, "sess001").exists(), "{layout}");
    }
}

#[test]
fn a_profile_without_a_cargo_lock_file_is_left_alone_and_gains_none() {
    let project = Project::new("no_lock", OLD_LAYOUT)
        .unwrap()
        .with_one_superseded_set();
    // Planning does not offer a profile without a lock file, so the file goes
    // missing after the plan is saved.
    let document = project.saved_plan();
    fs::remove_file(project.profile().join(".cargo-lock")).unwrap();

    let report = execute_persisted_plan_apply(&document, SystemTime::now()).unwrap();

    assert_eq!(report.entries[0].status, ApplyEntryStatus::SkipLocked);
    assert_eq!(remaining_files(&project.objects).len(), 5);
    assert!(!project.profile().join(".cargo-lock").exists());
    assert!(!project.profile().join(".cargo-build-lock").exists());
}

// The entry's path is the object directory itself, so an entry that is not
// planned for deletion must never reach whole-path deletion.
#[test]
fn an_entry_not_planned_for_deletion_leaves_the_object_directory_untouched() {
    for (action, requires_confirmation) in [
        ("preserve", false),
        ("delete", true),
        ("requires_confirmation", true),
    ] {
        let project = Project::new("not_planned", OLD_LAYOUT)
            .unwrap()
            .with_one_superseded_set();
        let mut document = project.saved_plan();
        let entry = &mut document.body.plan.entries[0];
        entry.action = action.to_owned();
        entry.requires_confirmation = requires_confirmation;
        document.id = PlanId::from_body(&document.body).unwrap();

        let report = execute_persisted_plan_apply(&document, SystemTime::now()).unwrap();

        assert_eq!(
            report.entries[0].status,
            ApplyEntryStatus::NotPlannedForDeletion,
            "{action}"
        );
        assert_eq!(remaining_files(&project.objects).len(), 5, "{action}");
        assert!(!project.profile().join(".cargo-build-lock").exists());
    }
}

#[test]
fn a_build_after_planning_makes_the_plan_stale_and_deletes_nothing() {
    let project = Project::new("stale", OLD_LAYOUT)
        .unwrap()
        .with_one_superseded_set();
    let document = project.saved_plan();
    project.reuse(UNIT_A, "sess002", "sess003");
    project.compile(UNIT_B, "sess003", 50, 300);
    project.link("sess003");

    let report = execute_persisted_plan_apply(&document, SystemTime::now()).unwrap();

    assert_eq!(report.entries[0].status, ApplyEntryStatus::SkipStalePlan);
    assert_eq!(remaining_files(&project.objects).len(), 7);
}

// A link that fails after planning removes the library and leaves the new set.
// Nothing beside the objects then shows which set is in use.
#[test]
fn a_failed_link_after_planning_makes_the_plan_stale_and_the_next_plan_empty() {
    let project = Project::new("failed_link", OLD_LAYOUT)
        .unwrap()
        .with_one_superseded_set();
    let document = project.saved_plan();
    project.reuse(UNIT_A, "sess002", "sess003");
    project.compile(UNIT_B, "sess003", 50, 300);
    fs::remove_file(project.objects.join(LINKED_OUTPUT)).unwrap();

    let report = execute_persisted_plan_apply(&document, SystemTime::now()).unwrap();
    let replanned = project.plan(
        PolicyKind::Conservative,
        &ActiveObservation::not_attempted(),
    );

    assert_eq!(report.entries[0].status, ApplyEntryStatus::SkipStalePlan);
    assert_eq!(remaining_files(&project.objects).len(), 6);
    assert!(superseded_entries(&replanned).is_empty());
}

#[test]
fn validation_reports_the_group_without_locking_or_deleting() {
    let project = Project::new("validate", OLD_LAYOUT)
        .unwrap()
        .with_one_superseded_set();
    let document = project.saved_plan();

    let report = validate_persisted_plan_for_apply(&document, SystemTime::now()).unwrap();

    assert_eq!(report.entries[0].status, ApplyEntryStatus::WouldDelete);
    assert_eq!(remaining_files(&project.objects).len(), 5);
    assert!(!project.profile().join(".cargo-build-lock").exists());
}

#[test]
fn a_redirected_object_directory_is_never_followed() {
    use std::os::unix::fs::symlink;
    let project = Project::new("symlink", OLD_LAYOUT)
        .unwrap()
        .with_one_superseded_set();
    let document = project.saved_plan();
    let moved = project.root.join("moved-deps");
    fs::rename(&project.objects, &moved).unwrap();
    symlink(&moved, &project.objects).unwrap();

    let report = execute_persisted_plan_apply(&document, SystemTime::now()).unwrap();

    assert_eq!(report.entries[0].status, ApplyEntryStatus::SkipStalePlan);
    assert_eq!(remaining_files(&moved).len(), 5);
}

#[test]
fn per_file_policies_plan_grouped_objects_once() {
    let project = Project::new("balanced", OLD_LAYOUT)
        .unwrap()
        .with_one_superseded_set();

    let plan = project.plan(PolicyKind::Balanced, &ActiveObservation::not_attempted());

    assert_eq!(superseded_entries(&plan)[0].action, PlanAction::Delete);
    let planned: Vec<&Path> = plan
        .entries
        .iter()
        .map(|entry| entry.snapshot.path.as_path())
        .collect();
    assert!(!planned.contains(&project.object(UNIT_A, "sess001").as_path()));
    assert!(!planned.contains(&project.object(UNIT_B, "sess001").as_path()));
    assert!(planned.contains(&project.object(UNIT_B, "sess002").as_path()));
    // Apply works through a plan in order. The group comes before the files of
    // its directory, because deleting those first would change what the
    // directory's sets look like and make the group stale.
    let group = plan
        .entries
        .iter()
        .position(|entry| entry.artifact_class == ArtifactClass::SupersededObjects);
    let current_object = planned
        .iter()
        .position(|planned| *planned == project.object(UNIT_B, "sess002"));
    assert!(group < current_object, "{group:?} {current_object:?}");
}

#[test]
fn a_per_file_plan_deletes_the_group_before_the_objects_beside_it() {
    let project = Project::new("balanced_apply", OLD_LAYOUT)
        .unwrap()
        .with_one_superseded_set();
    let idle_since = SystemTime::now() - Duration::from_secs(72 * 3600);
    for file in [
        project.target().join(".rustc_info.json"),
        project.profile().join(".cargo-lock"),
        project.objects.join(LINKED_OUTPUT),
    ] {
        fs::File::open(file)
            .unwrap()
            .set_modified(idle_since)
            .unwrap();
    }
    age(&project.target(), idle_since);
    let plan = project.plan(PolicyKind::Balanced, &ActiveObservation::not_attempted());
    let index_of = |class: ArtifactClass, path: &Path| {
        plan.entries
            .iter()
            .position(|entry| entry.artifact_class == class && entry.snapshot.path == path)
            .unwrap_or_else(|| panic!("{class:?} {} is planned", path.display()))
    };
    let group = index_of(ArtifactClass::SupersededObjects, &project.objects);
    let current_object = index_of(
        ArtifactClass::DepsOutput,
        &project.object(UNIT_B, "sess002"),
    );

    let report = execute_persisted_plan_apply(&save(&plan), SystemTime::now()).unwrap();

    assert_eq!(
        report.entries[current_object].status,
        ApplyEntryStatus::Deleted,
        "{:?}",
        report.entries[current_object]
    );
    assert_eq!(
        report.entries[group].status,
        ApplyEntryStatus::Deleted,
        "{:?}",
        report.entries[group]
    );
    assert!(!project.object(UNIT_B, "sess001").exists());
}

#[test]
fn a_configured_skip_inside_the_directory_protects_the_group() {
    let project = Project::new("skip", OLD_LAYOUT)
        .unwrap()
        .with_one_superseded_set();
    let scanner = ScannerOptions {
        skipped_paths: vec![project.object(UNIT_A, "sess001")],
        ..ScannerOptions::default()
    };
    let plan = build_plan_from_roots_with_active_observation(
        [&project.root],
        PolicyKind::Conservative,
        &scanner,
        &InventoryOptions::default(),
        &PlannerOptions::default(),
        &ActiveObservation::not_attempted(),
        SystemTime::now(),
    )
    .unwrap();
    assert!(superseded_entries(&plan).is_empty());
}

#[test]
fn a_configured_skip_at_or_above_the_directory_protects_the_group() {
    let project = Project::new("skip_above", OLD_LAYOUT)
        .unwrap()
        .with_one_superseded_set();
    for skipped in [project.objects.clone(), project.profile(), project.target()] {
        let scanner = ScannerOptions {
            skipped_paths: vec![skipped.clone()],
            ..ScannerOptions::default()
        };
        let plan = build_plan_from_roots_with_active_observation(
            [&project.root],
            PolicyKind::Conservative,
            &scanner,
            &InventoryOptions::default(),
            &PlannerOptions::default(),
            &ActiveObservation::not_attempted(),
            SystemTime::now(),
        )
        .unwrap();
        assert!(
            superseded_entries(&plan).is_empty(),
            "skip {}",
            skipped.display()
        );
    }
}

// The object directory is read-only, so no object can be removed. The entry
// must not be reported as deleted, and must say how far it got.
#[test]
fn a_deletion_that_fails_is_reported_as_failed_with_its_progress() {
    use std::os::unix::fs::PermissionsExt;
    let project = Project::new("delete_failed", OLD_LAYOUT)
        .unwrap()
        .with_one_superseded_set();
    let document = project.saved_plan();
    let before = remaining_files(&project.objects);
    let set_mode =
        |mode| fs::set_permissions(&project.objects, fs::Permissions::from_mode(mode)).unwrap();
    set_mode(0o555);
    if fs::File::create(project.objects.join("probe")).is_ok() {
        // Running as root: permissions do not stop the deletion.
        return;
    }

    let report = execute_persisted_plan_apply(&document, SystemTime::now()).unwrap();
    set_mode(0o755);

    let entry = &report.entries[0];
    assert_eq!(entry.status, ApplyEntryStatus::DeleteFailed, "{entry:?}");
    assert!(
        entry.reason.contains("removed 0 of 2 superseded objects"),
        "{entry:?}"
    );
    assert_eq!(entry.deleted_bytes, None);
    assert_eq!(report.totals.failed_count, 1);
    assert_eq!(report.totals.applied_count, 0);
    assert_eq!(remaining_files(&project.objects), before);
}
