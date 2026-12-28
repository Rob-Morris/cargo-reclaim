#![cfg(unix)]

mod common;

use std::error::Error;
use std::fs;
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

use serde_json::Value;

const STEM: &str = "app-0123456789abcdef";
const UNIT: &str = "05f7wqr8ve387sbhs8fweuy8t";

struct Temp(PathBuf);

impl Temp {
    fn new(name: &str) -> Result<Self, Box<dyn Error>> {
        let unique = SystemTime::now().duration_since(UNIX_EPOCH)?.as_nanos();
        let path = common::temp_root()?.join(format!(
            "cargo_reclaim_skip_paths_{name}_{}_{unique}",
            std::process::id()
        ));
        fs::create_dir_all(&path)?;
        Ok(Self(path))
    }
}

impl Drop for Temp {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

/// A project named `project` with an incremental cache and one superseded
/// object set in `target/debug`.
fn write_project(temp: &Path) -> Result<(), Box<dyn Error>> {
    let project = temp.join("project");
    let debug = project.join("target/debug");
    fs::create_dir_all(debug.join("incremental/session"))?;
    fs::create_dir_all(debug.join("deps"))?;
    fs::write(project.join("Cargo.toml"), "[package]\nname = \"app\"\n")?;
    fs::write(project.join("target/.rustc_info.json"), "{}")?;
    common::leave_cargo_lock(&debug)?;
    fs::write(debug.join("incremental/session/cache"), b"cache")?;
    for session in ["sess001", "sess002"] {
        fs::write(
            debug.join(format!("deps/{STEM}.{UNIT}.{session}.rcgu.o")),
            session,
        )?;
    }
    fs::write(
        debug.join(format!("deps/lib{STEM}.rlib")),
        format!("{STEM}.{UNIT}.sess002.rcgu.o/\n"),
    )?;
    Ok(())
}

/// The classes a plan would delete, planned from inside `temp` so that a
/// relative root or skip means something.
fn planned_deletions(
    temp: &Path,
    root: &Path,
    skip: Option<&Path>,
    extra: &[&str],
) -> Result<Vec<String>, Box<dyn Error>> {
    let mut command = common::cargo_reclaim_command(temp);
    command.current_dir(temp).args(["plan", "--json"]);
    command.args(extra);
    if let Some(skip) = skip {
        command.arg("--skip").arg(skip);
    }
    let output = command.arg(root).output()?;
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let document: Value = serde_json::from_slice(&output.stdout)?;
    Ok(document["entries"]
        .as_array()
        .expect("entries")
        .iter()
        .filter(|entry| entry["action"] == "delete")
        .map(|entry| entry["artifact_class"].as_str().expect("class").to_string())
        .collect())
}

/// Each way of writing the root and the skip: relative or absolute.
fn spellings(temp: &Path, skip: &str) -> Vec<(PathBuf, PathBuf)> {
    let relative_root = PathBuf::from("project");
    let relative_skip = relative_root.join(skip);
    let mut spellings = Vec::new();
    for root in [relative_root, temp.join("project")] {
        for skip in [relative_skip.clone(), temp.join(&relative_skip)] {
            spellings.push((root.clone(), skip));
        }
    }
    spellings
}

#[test]
fn a_skip_protects_a_cache_however_the_root_and_the_skip_are_written() -> Result<(), Box<dyn Error>>
{
    let temp = Temp::new("cache")?;
    write_project(&temp.0)?;
    let conservative = ["--policy", "conservative"];
    assert!(
        planned_deletions(&temp.0, Path::new("project"), None, &conservative)?
            .contains(&"incremental".to_string())
    );

    for (root, skip) in spellings(&temp.0, "target/debug/incremental/session") {
        let deleted = planned_deletions(&temp.0, &root, Some(&skip), &conservative)?;
        assert!(
            !deleted.contains(&"incremental".to_string()),
            "root {} skip {}: {deleted:?}",
            root.display(),
            skip.display()
        );
    }
    Ok(())
}

#[test]
fn a_skip_protects_an_object_group_however_the_root_and_the_skip_are_written()
-> Result<(), Box<dyn Error>> {
    let temp = Temp::new("objects")?;
    write_project(&temp.0)?;
    let conservative = ["--policy", "conservative"];
    assert!(
        planned_deletions(&temp.0, Path::new("project"), None, &conservative)?
            .contains(&"superseded_objects".to_string())
    );

    for (root, skip) in spellings(&temp.0, "target/debug/deps") {
        let deleted = planned_deletions(&temp.0, &root, Some(&skip), &conservative)?;
        assert!(
            !deleted.contains(&"superseded_objects".to_string()),
            "root {} skip {}: {deleted:?}",
            root.display(),
            skip.display()
        );
    }
    Ok(())
}

#[test]
fn a_skip_protects_a_whole_target_however_the_root_and_the_skip_are_written()
-> Result<(), Box<dyn Error>> {
    let temp = Temp::new("target")?;
    write_project(&temp.0)?;
    let whole = ["--policy", "aggressive", "--whole-target", "delete"];
    assert_eq!(
        planned_deletions(&temp.0, Path::new("project"), None, &whole)?,
        ["whole_target"]
    );

    // A skip inside the target, and the target itself.
    for skip in ["target/debug/deps", "target"] {
        for (root, skip) in spellings(&temp.0, skip) {
            let deleted = planned_deletions(&temp.0, &root, Some(&skip), &whole)?;
            assert!(
                !deleted.contains(&"whole_target".to_string()),
                "root {} skip {}: {deleted:?}",
                root.display(),
                skip.display()
            );
        }
    }
    Ok(())
}

#[test]
fn an_ignored_target_is_left_alone_however_the_root_and_the_path_are_written()
-> Result<(), Box<dyn Error>> {
    let temp = Temp::new("ignore")?;
    write_project(&temp.0)?;
    let conservative = ["--policy", "conservative"];

    for (root, ignored) in spellings(&temp.0, "target") {
        let mut command = common::cargo_reclaim_command(&temp.0);
        let output = command
            .current_dir(&temp.0)
            .args(["plan", "--json"])
            .args(conservative)
            .arg("--ignore")
            .arg(&ignored)
            .arg(&root)
            .output()?;
        assert!(output.status.success());
        let document: Value = serde_json::from_slice(&output.stdout)?;
        assert_eq!(
            document["totals"]["delete_candidate_count"],
            0,
            "root {} ignore {}",
            root.display(),
            ignored.display()
        );
    }
    Ok(())
}
