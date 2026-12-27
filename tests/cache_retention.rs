mod common;

use std::error::Error;
use std::fs::{self, File, FileTimes};
use std::path::PathBuf;
use std::time::{Duration, SystemTime};

use cargo_reclaim::{
    InventoryOptions, PlanAction, PlannerOptions, PolicyKind, ScannerOptions,
    build_plan_from_roots_with_options, parse_config,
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
    assert_eq!(config.background.retention_for_free_bytes(50 * gib), None);
    assert_eq!(config.background.retention_for_free_bytes(40 * gib), None);
    assert_eq!(
        config.background.retention_for_free_bytes(30 * gib),
        Some(Duration::from_secs(4 * 3600))
    );
    assert_eq!(
        config.background.retention_for_free_bytes(20 * gib),
        Some(Duration::from_secs(4 * 3600))
    );
    assert_eq!(
        config.background.retention_for_free_bytes(10 * gib),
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
[[background.retention]]
min_free_disk = "40 GiB"
recent_write_keep_window = "4h"
[[background.retention]]
min_free_disk = "{threshold}"
recent_write_keep_window = "{age}"
"#
        );
        assert!(parse_config(&input).is_err());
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
        !target.join("debug/.cargo-lock").exists(),
        "planning must remain read-only"
    );
    Ok(())
}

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
