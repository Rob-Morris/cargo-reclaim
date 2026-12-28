mod common;

use std::error::Error;
use std::fs;
#[cfg(unix)]
use std::fs::{File, FileTimes};
use std::path::PathBuf;
use std::time::{Duration, SystemTime};

use cargo_reclaim::{
    ConfigError, InventoryOptions, PlanAction, PlannerOptions, PolicyKind, PressureRetention,
    ScannerOptions, build_plan_from_roots_with_options, parse_config,
};

#[test]
fn pressure_retention_uses_the_most_severe_breached_tier() -> Result<(), Box<dyn Error>> {
    let config = parse_config(
        r#"
version = 1
[planner]
recent_write_keep_window = "48h"
[[background.retention]]
min_free_disk = "20 GiB"
recent_write_keep_window = "15m"
[[background.retention]]
min_free_disk = "40 GiB"
recent_write_keep_window = "4h"
"#,
    )?;
    let gib = 1024 * 1024 * 1024;
    assert_eq!(
        config
            .background
            .pressure_keep_window_for_free_bytes(50 * gib),
        None
    );
    assert_eq!(
        config
            .background
            .pressure_keep_window_for_free_bytes(40 * gib),
        None
    );
    assert_eq!(
        config
            .background
            .pressure_keep_window_for_free_bytes(30 * gib),
        Some(Duration::from_secs(4 * 3600))
    );
    assert_eq!(
        config
            .background
            .pressure_keep_window_for_free_bytes(20 * gib),
        Some(Duration::from_secs(4 * 3600))
    );
    assert_eq!(
        config
            .background
            .pressure_keep_window_for_free_bytes(10 * gib),
        Some(Duration::from_secs(15 * 60))
    );
    assert_eq!(
        config.recent_write_keep_window,
        Some(Duration::from_secs(48 * 3600))
    );
    Ok(())
}

#[test]
fn pressure_retention_rejects_duplicate_thresholds_and_inverted_ages() {
    for (threshold, age) in [("40 GiB", "1h"), ("20 GiB", "8h")] {
        let input = format!(
            r#"
version = 1
[planner]
recent_write_keep_window = "48h"
[[background.retention]]
min_free_disk = "40 GiB"
recent_write_keep_window = "4h"
[[background.retention]]
min_free_disk = "{threshold}"
recent_write_keep_window = "{age}"
"#
        );
        assert!(matches!(
            parse_config(&input),
            Err(ConfigError::InvalidPressureRetention)
        ));
    }
}

// The shape in use on a real machine: it must keep loading under the same key.
#[test]
fn pressure_retention_loads_a_normal_window_with_two_shorter_tiers() -> Result<(), Box<dyn Error>> {
    let config = parse_config(
        r#"
version = 1
[planner]
recent_write_keep_window = "48h"
[[background.retention]]
min_free_disk = "40 GiB"
recent_write_keep_window = "4h"
[[background.retention]]
min_free_disk = "20 GiB"
recent_write_keep_window = "45m"
"#,
    )?;
    let gib = 1024 * 1024 * 1024;
    assert_eq!(
        config.recent_write_keep_window,
        Some(Duration::from_secs(48 * 3600))
    );
    assert_eq!(
        config.background.pressure_tiers,
        vec![
            PressureRetention {
                min_free_disk_bytes: 40 * gib,
                recent_write_keep_window: Duration::from_secs(4 * 3600),
            },
            PressureRetention {
                min_free_disk_bytes: 20 * gib,
                recent_write_keep_window: Duration::from_secs(45 * 60),
            },
        ]
    );
    assert_eq!(
        config
            .background
            .pressure_keep_window_for_free_bytes(19 * gib),
        Some(Duration::from_secs(45 * 60))
    );
    Ok(())
}

// A tier may only shorten the normal window. With no normal window, or a shorter
// one, a tier would protect more under pressure than without it.
#[test]
fn pressure_retention_needs_a_normal_window_no_shorter_than_any_tier() {
    let tier = r#"
[[background.retention]]
min_free_disk = "40 GiB"
recent_write_keep_window = "4h"
"#;
    for normal in ["", "[planner]\nrecent_write_keep_window = \"1h\"\n"] {
        let input = format!("version = 1\n{normal}{tier}");
        assert!(
            matches!(
                parse_config(&input),
                Err(ConfigError::PressureRetentionExceedsKeepWindow)
            ),
            "accepted: {input}"
        );
    }
    // Equal to the normal window is allowed, and so is a window from the other keys.
    for normal in [
        "[planner]\nrecent_write_keep_window = \"4h\"\n",
        "[planner]\nkeep_days = 1\n",
        "[policy]\nkeep_recent_projects = \"7d\"\n",
    ] {
        let input = format!("version = 1\n{normal}{tier}");
        assert!(parse_config(&input).is_ok(), "rejected: {input}");
    }
}

#[test]
fn conservative_inventory_measures_caches_and_preserves_compiled_outputs()
-> Result<(), Box<dyn Error>> {
    let temp = Temp::new()?;
    let target = temp.0.join("target");
    fs::create_dir_all(&target)?;
    fs::write(target.join(".rustc_info.json"), "{}")?;
    let profiles = ["debug", "release", "fast", "aarch64-apple-darwin/debug"];
    for profile in profiles {
        let base = target.join(profile);
        fs::create_dir_all(base.join("incremental/session"))?;
        common::leave_cargo_lock(&base)?;
        fs::create_dir_all(base.join("deps"))?;
        fs::create_dir_all(base.join(".fingerprint/broken"))?;
        fs::write(base.join("incremental/session/cache"), b"cache")?;
        fs::write(base.join("app"), b"executable")?;
        fs::write(base.join("deps/test-binary"), b"test")?;
        fs::write(base.join(".fingerprint/broken/lib.json"), b"not-json")?;
    }
    let plan = build_plan_from_roots_with_options(
        [&target],
        PolicyKind::Conservative,
        &ScannerOptions::default(),
        &InventoryOptions::default(),
        &PlannerOptions::default(),
        SystemTime::now(),
    )?;
    assert_eq!(plan.entries.len(), 4);
    assert!(
        plan.entries
            .iter()
            .all(|entry| entry.snapshot.path.ends_with("incremental")
                && entry.snapshot.size_bytes == 5
                && entry.action == PlanAction::Delete)
    );
    assert!(
        !target.join("debug/.cargo-build-lock").exists(),
        "planning must remain read-only"
    );
    Ok(())
}

// Setting a directory's time opens the directory, which only Unix allows.
#[cfg(unix)]
#[test]
fn conservative_inventory_uses_latest_descendant_write_and_respects_skips()
-> Result<(), Box<dyn Error>> {
    let temp = Temp::new()?;
    let target = temp.0.join("target");
    let cache = target.join("debug/incremental");
    fs::create_dir_all(cache.join("session"))?;
    fs::write(target.join(".rustc_info.json"), "{}")?;
    fs::write(cache.join("session/cache"), b"new cache write")?;
    let now = SystemTime::now();
    File::open(&cache)?
        .set_times(FileTimes::new().set_modified(now - Duration::from_secs(3600)))?;
    let options = PlannerOptions {
        recent_write_keep_window: Some(Duration::from_secs(60)),
        ..Default::default()
    };
    let plan = build_plan_from_roots_with_options(
        [&target],
        PolicyKind::Conservative,
        &ScannerOptions::default(),
        &InventoryOptions::default(),
        &options,
        now,
    )?;
    assert_eq!(plan.entries.len(), 1);
    assert_eq!(plan.entries[0].action, PlanAction::SkipActive);
    let scanner = ScannerOptions {
        skipped_paths: vec![cache.join("session")],
        ..Default::default()
    };
    let skipped = build_plan_from_roots_with_options(
        [&target],
        PolicyKind::Conservative,
        &scanner,
        &InventoryOptions::default(),
        &options,
        now,
    )?;
    assert!(skipped.entries.is_empty());
    Ok(())
}

#[test]
fn conservative_inventory_normalizes_descendant_skip_paths() -> Result<(), Box<dyn Error>> {
    let temp = Temp::new()?;
    let target = temp.0.join("target");
    let cache = target.join("debug/incremental");
    fs::create_dir_all(cache.join("session"))?;
    fs::create_dir_all(temp.0.join("alias"))?;
    fs::write(target.join(".rustc_info.json"), "{}")?;
    fs::write(cache.join("session/cache"), b"protected")?;
    let equivalent_skips = [
        cache.join("session"),
        temp.0.join("alias/../target/debug/incremental/session"),
    ];
    let equivalent_roots = [target.clone(), temp.0.join("alias/../target")];
    for root in &equivalent_roots {
        for skip in &equivalent_skips {
            let scanner = ScannerOptions {
                skipped_paths: vec![skip.clone()],
                ..Default::default()
            };
            let plan = build_plan_from_roots_with_options(
                [root],
                PolicyKind::Conservative,
                &scanner,
                &InventoryOptions::default(),
                &PlannerOptions::default(),
                SystemTime::now(),
            )?;
            assert!(
                plan.entries.is_empty(),
                "a skipped descendant must preserve the aggregate cache: root={}, skip={}",
                root.display(),
                skip.display()
            );
            assert_eq!(fs::read(cache.join("session/cache"))?, b"protected");
        }
    }
    Ok(())
}

/// A project whose target has, in each profile, an incremental cache beside a
/// `tmp` directory and outputs, all last written `age` ago.
#[cfg(unix)]
fn idle_project(temp: &Temp, name: &str, cache_bytes: usize, age: Duration) -> PathBuf {
    let project = temp.0.join(name);
    let target = project.join("target");
    fs::create_dir_all(target.join("tmp")).unwrap();
    fs::write(project.join("Cargo.toml"), "[package]\nname = \"app\"\n").unwrap();
    fs::write(target.join(".rustc_info.json"), "{}").unwrap();
    fs::write(target.join("tmp/scratch"), b"tmp").unwrap();
    for profile in ["debug", "aarch64-apple-darwin/release"] {
        let profile = target.join(profile);
        fs::create_dir_all(profile.join("incremental/session")).unwrap();
        fs::create_dir_all(profile.join("tmp")).unwrap();
        fs::create_dir_all(profile.join("deps")).unwrap();
        fs::create_dir_all(profile.join(".fingerprint/unit")).unwrap();
        fs::write(
            profile.join("incremental/session/cache"),
            vec![0; cache_bytes],
        )
        .unwrap();
        fs::write(profile.join("tmp/scratch"), b"tmp").unwrap();
        fs::write(profile.join("deps/libdep.rlib"), b"rlib").unwrap();
        common::leave_cargo_lock(&profile).unwrap();
    }
    set_modified_recursively(&target, SystemTime::now() - age);
    project
}

#[cfg(unix)]
fn set_modified_recursively(path: &std::path::Path, modified: SystemTime) {
    if path.is_dir() {
        for entry in fs::read_dir(path).unwrap() {
            set_modified_recursively(&entry.unwrap().path(), modified);
        }
    }
    File::open(path).unwrap().set_modified(modified).unwrap();
}

#[cfg(unix)]
fn conservative_plan(
    roots: &[&PathBuf],
    scanner: &ScannerOptions,
    options: &PlannerOptions,
) -> cargo_reclaim::Plan {
    build_plan_from_roots_with_options(
        roots.iter().copied(),
        PolicyKind::Conservative,
        scanner,
        &InventoryOptions::default(),
        options,
        SystemTime::now(),
    )
    .unwrap()
}

#[cfg(unix)]
fn actions(
    plan: &cargo_reclaim::Plan,
    class: cargo_reclaim::ArtifactClass,
) -> Vec<(&std::path::Path, &PlanAction)> {
    plan.entries
        .iter()
        .filter(|entry| entry.artifact_class == class)
        .map(|entry| (entry.snapshot.path.as_path(), &entry.action))
        .collect()
}

#[cfg(unix)]
const HOUR: Duration = Duration::from_secs(3600);

// The policy, the README and the docs promise these two classes and no other.
// Each must be plannable from a real tree, in every profile.
#[cfg(unix)]
#[test]
fn conservative_plans_every_class_the_policy_may_delete() -> Result<(), Box<dyn Error>> {
    use cargo_reclaim::ArtifactClass;
    let temp = Temp::new()?;
    let project = idle_project(&temp, "app", 5, 72 * HOUR);
    let target = project.join("target");
    // Two sessions of one crate: the earlier set is superseded.
    let deps = target.join("debug/deps");
    let object = |session: &str| {
        deps.join(format!(
            "app-0123456789abcdef.05f7wqr8ve387sbhs8fweuy8t.{session}.rcgu.o"
        ))
    };
    fs::write(object("sess001"), b"old")?;
    fs::write(object("sess002"), b"new")?;
    File::open(object("sess001"))?.set_modified(SystemTime::now() - 80 * HOUR)?;
    File::open(object("sess002"))?.set_modified(SystemTime::now() - 79 * HOUR)?;
    // The library the second session linked. An rlib names its members.
    let library = deps.join("libapp-0123456789abcdef.rlib");
    fs::write(
        &library,
        object("sess002").file_name().unwrap().as_encoded_bytes(),
    )?;
    File::open(&library)?.set_modified(SystemTime::now() - 79 * HOUR)?;
    File::open(&deps)?.set_modified(SystemTime::now() - 72 * HOUR)?;
    let options = PlannerOptions {
        recent_write_keep_window: Some(48 * HOUR),
        ..Default::default()
    };

    let plan = conservative_plan(&[&project], &ScannerOptions::default(), &options);

    let deleted = |class| {
        let mut paths = actions(&plan, class)
            .into_iter()
            .filter(|(_, action)| **action == PlanAction::Delete)
            .map(|(path, _)| path.strip_prefix(&target).unwrap().to_path_buf())
            .collect::<Vec<_>>();
        paths.sort();
        paths
    };
    assert_eq!(
        deleted(ArtifactClass::Incremental),
        [
            "aarch64-apple-darwin/release/incremental",
            "debug/incremental"
        ]
        .map(PathBuf::from)
    );
    assert_eq!(
        deleted(ArtifactClass::SupersededObjects),
        [PathBuf::from("debug/deps")]
    );
    for entry in &plan.entries {
        assert!(
            PolicyKind::is_conservative_removable_class(entry.artifact_class),
            "conservative planned {:?}",
            entry.artifact_class
        );
    }
    Ok(())
}

// Apply refuses every class but superseded objects while anything in the target
// was written inside the keep window. Planning must refuse them too, under every
// policy, or a budget spends itself on that target and the run frees nothing.
#[cfg(unix)]
#[test]
fn a_budget_passes_over_an_active_target_for_an_idle_one() -> Result<(), Box<dyn Error>> {
    for policy in [PolicyKind::Conservative, PolicyKind::Balanced] {
        let temp = Temp::new()?;
        let active = idle_project(&temp, "active", 100, 72 * HOUR);
        let idle = idle_project(&temp, "idle", 50, 72 * HOUR);
        // A build rewrote a fingerprint. The caches are old, and so is every
        // path a per-file inventory lists: it does not look inside the unit.
        fs::write(
            active.join("target/debug/.fingerprint/unit/invoked.timestamp"),
            b"rebuilt",
        )?;
        let options = PlannerOptions {
            recent_write_keep_window: Some(48 * HOUR),
            minimum_reclaim_bytes: Some(40),
            ..Default::default()
        };

        let plan = build_plan_from_roots_with_options(
            [&active, &idle],
            policy,
            &ScannerOptions::default(),
            &InventoryOptions::default(),
            &options,
            SystemTime::now(),
        )?;

        let offered_from_active = plan
            .entries
            .iter()
            .filter(|entry| {
                entry.snapshot.path.starts_with(&active) && entry.action == PlanAction::Delete
            })
            .map(|entry| entry.snapshot.path.clone())
            .collect::<Vec<_>>();
        assert_eq!(offered_from_active, Vec::<PathBuf>::new(), "{policy:?}");
        let idle_deletes = plan
            .entries
            .iter()
            .filter(|entry| {
                entry.snapshot.path.starts_with(&idle) && entry.action == PlanAction::Delete
            })
            .map(|entry| entry.snapshot.size_bytes)
            .sum::<u64>();
        assert!(
            idle_deletes >= 40,
            "{policy:?}: the idle target must meet the budget"
        );
    }
    Ok(())
}

// Apply rechecks a whole target for recent writes before deleting it, so the
// plan must not offer one on the strength of the directory's own time.
#[cfg(unix)]
#[test]
fn a_whole_target_with_a_recent_write_inside_is_not_offered() -> Result<(), Box<dyn Error>> {
    use cargo_reclaim::{ArtifactClass, WholeTargetMode};
    let temp = Temp::new()?;
    let active = idle_project(&temp, "active", 5, 72 * HOUR);
    let idle = idle_project(&temp, "idle", 5, 72 * HOUR);
    fs::write(
        active.join("target/debug/.fingerprint/unit/invoked.timestamp"),
        b"rebuilt",
    )?;
    let options = PlannerOptions {
        recent_write_keep_window: Some(48 * HOUR),
        whole_target_mode: WholeTargetMode::DeleteConfirmed,
        ..Default::default()
    };

    let plan = build_plan_from_roots_with_options(
        [&active, &idle],
        PolicyKind::Aggressive,
        &ScannerOptions::default(),
        &InventoryOptions::default(),
        &options,
        SystemTime::now(),
    )?;

    let targets = actions(&plan, ArtifactClass::WholeTarget);
    assert_eq!(
        targets,
        [
            (active.join("target").as_path(), &PlanAction::SkipActive),
            (idle.join("target").as_path(), &PlanAction::Delete),
        ]
    );
    Ok(())
}

// A disruptive trigger waives the target-wide protection, but apply still
// refuses a cache with a write of its own inside the keep window.
#[cfg(unix)]
#[test]
fn interrupting_builds_still_preserves_a_cache_with_a_recent_write_of_its_own()
-> Result<(), Box<dyn Error>> {
    use cargo_reclaim::ArtifactClass;
    let temp = Temp::new()?;
    let project = idle_project(&temp, "app", 5, 72 * HOUR);
    let written = project.join("target/debug/incremental");
    fs::write(written.join("session/cache"), b"rewritten")?;
    let options = PlannerOptions {
        recent_write_keep_window: Some(48 * HOUR),
        interrupt_active_build: true,
        ..Default::default()
    };

    let plan = conservative_plan(&[&project], &ScannerOptions::default(), &options);

    let caches = actions(&plan, ArtifactClass::Incremental);
    assert_eq!(caches.len(), 2);
    for (path, action) in caches {
        let expected = if path == written {
            PlanAction::SkipActive
        } else {
            PlanAction::Delete
        };
        assert_eq!(*action, expected, "{}", path.display());
    }
    Ok(())
}

// Apply deletes a cache only under the profile's Cargo locks, and takes them
// only where Cargo left a lock file. A cache it will always refuse must not be
// offered, or it uses up a budget.
#[cfg(unix)]
#[test]
fn a_cache_in_a_profile_without_a_cargo_lock_file_is_not_offered() -> Result<(), Box<dyn Error>> {
    for policy in [PolicyKind::Conservative, PolicyKind::Balanced] {
        let temp = Temp::new()?;
        let unlocked = idle_project(&temp, "unlocked", 100, 72 * HOUR);
        let locked = idle_project(&temp, "locked", 50, 72 * HOUR);
        for profile in ["debug", "aarch64-apple-darwin/release"] {
            let profile = unlocked.join("target").join(profile);
            fs::remove_file(profile.join(".cargo-lock"))?;
            File::open(&profile)?.set_modified(SystemTime::now() - 72 * HOUR)?;
        }
        let options = PlannerOptions {
            recent_write_keep_window: Some(48 * HOUR),
            minimum_reclaim_bytes: Some(40),
            ..Default::default()
        };

        let plan = build_plan_from_roots_with_options(
            [&unlocked, &locked],
            policy,
            &ScannerOptions::default(),
            &InventoryOptions::default(),
            &options,
            SystemTime::now(),
        )?;

        let caches = plan
            .entries
            .iter()
            .filter(|entry| entry.artifact_class == cargo_reclaim::ArtifactClass::Incremental)
            .collect::<Vec<_>>();
        assert_eq!(caches.len(), 4, "{policy:?}");
        for cache in &caches {
            if cache.snapshot.path.starts_with(&unlocked) {
                assert_eq!(cache.action, PlanAction::Preserve, "{policy:?}");
                assert!(
                    cache.policy_reason.contains("no Cargo lock file"),
                    "{policy:?}: {}",
                    cache.policy_reason
                );
            }
        }
        assert!(
            caches
                .iter()
                .any(|cache| cache.snapshot.path.starts_with(&locked)
                    && cache.action == PlanAction::Delete),
            "{policy:?}: the budget must be met from the profile that can be locked"
        );
    }
    Ok(())
}

// The keep-window walk must not turn an unreadable or vanishing path into a
// failed plan: it means the target cannot be shown to be idle.
#[cfg(unix)]
#[test]
fn a_target_that_cannot_be_walked_is_treated_as_active() -> Result<(), Box<dyn Error>> {
    use cargo_reclaim::ArtifactClass;
    use std::os::unix::fs::PermissionsExt;
    let temp = Temp::new()?;
    let project = idle_project(&temp, "app", 5, 72 * HOUR);
    let unreadable = project.join("target/debug/.fingerprint");
    let options = PlannerOptions {
        recent_write_keep_window: Some(48 * HOUR),
        ..Default::default()
    };

    fs::set_permissions(&unreadable, fs::Permissions::from_mode(0o000))?;
    let plan = build_plan_from_roots_with_options(
        [&project],
        PolicyKind::Conservative,
        &ScannerOptions::default(),
        &InventoryOptions::default(),
        &options,
        SystemTime::now(),
    );
    fs::set_permissions(&unreadable, fs::Permissions::from_mode(0o755))?;

    let plan = plan?;
    let caches = actions(&plan, ArtifactClass::Incremental);
    assert_eq!(caches.len(), 2);
    assert!(
        caches
            .iter()
            .all(|(_, action)| **action == PlanAction::SkipActive),
        "{caches:?}"
    );
    // The reason is the failed check, not a write that was never seen.
    for entry in &plan.entries {
        if entry.artifact_class == ArtifactClass::Incremental {
            assert!(
                entry
                    .policy_reason
                    .contains("cannot check the target for recent writes"),
                "{}",
                entry.policy_reason
            );
            assert!(
                entry.policy_reason.contains("Permission denied"),
                "{}",
                entry.policy_reason
            );
        }
    }
    Ok(())
}

// Without a keep window nothing asks whether the target is active, so the
// target is not walked and an unreadable directory changes nothing.
#[cfg(unix)]
#[test]
fn the_target_is_walked_only_when_a_keep_window_is_set() -> Result<(), Box<dyn Error>> {
    use cargo_reclaim::ArtifactClass;
    use std::os::unix::fs::PermissionsExt;
    let temp = Temp::new()?;
    let project = idle_project(&temp, "app", 5, HOUR);
    let unreadable = project.join("target/debug/.fingerprint");

    fs::set_permissions(&unreadable, fs::Permissions::from_mode(0o000))?;
    let plan = build_plan_from_roots_with_options(
        [&project],
        PolicyKind::Conservative,
        &ScannerOptions::default(),
        &InventoryOptions::default(),
        &PlannerOptions::default(),
        SystemTime::now(),
    );
    fs::set_permissions(&unreadable, fs::Permissions::from_mode(0o755))?;

    let plan = plan?;
    let caches = actions(&plan, ArtifactClass::Incremental);
    assert_eq!(caches.len(), 2);
    assert!(
        caches
            .iter()
            .all(|(_, action)| **action == PlanAction::Delete)
    );
    Ok(())
}

struct Temp(PathBuf);
impl Temp {
    fn new() -> Result<Self, Box<dyn Error>> {
        // Tests run on parallel threads, and a clock reading can repeat.
        static NEXT: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);
        let path = common::temp_root()?.join(format!(
            "cargo_cache_retention_{}_{}_{}",
            std::process::id(),
            SystemTime::now()
                .duration_since(SystemTime::UNIX_EPOCH)?
                .as_nanos(),
            NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed)
        ));
        fs::create_dir(&path)?;
        Ok(Self(path))
    }
}
impl Drop for Temp {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}
