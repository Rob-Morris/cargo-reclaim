//! Cleanup against a build by a real Cargo, held open in the middle.
//!
//! Which lock files Cargo takes, and where, changed between releases, so a
//! fixture that fakes them can agree with the code and still be wrong. These
//! tests run the toolchain that runs the test suite. To run them against
//! another one, set `CARGO_RECLAIM_TEST_TOOLCHAIN` to a toolchain directory,
//! for example `~/.rustup/toolchains/1.97.0-aarch64-apple-darwin`.
//!
//! No network is used: the fixture crate has no dependencies.

#![cfg(unix)]

mod common;

use std::error::Error;
use std::fs::{self, File};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::Once;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use cargo_reclaim::{
    ActiveObservation, ApplyEntryStatus, ApplyReport, DISABLE_ACTIVE_PROCESS_DETECTION_ENV,
    InventoryOptions, PersistedPlan, PlanCommandKind, PlanInvocation, PlannerOptions, PolicyKind,
    SavePlanOptions, ScannerOptions, build_plan_from_roots_with_active_observation,
    execute_persisted_plan_apply, persist_plan,
};
use fs2::FileExt;

const TOOLCHAIN_ENV: &str = "CARGO_RECLAIM_TEST_TOOLCHAIN";
const CRATE: &str = "held_app";
/// How long a step may take before the test fails instead of hanging.
const STEP_LIMIT: Duration = Duration::from_secs(120);

/// Runs rustc, but first waits for the `release` file when compiling the
/// fixture crate. Cargo is then provably in the middle of a build for as long
/// as the test needs. The wait is bounded so a failed test cannot leave a
/// process behind.
const HOLDING_RUSTC_WRAPPER: &str = r#"#!/bin/sh
case " $* " in
*" --crate-name held_app "*)
    : > "$HOLD_DIR/started"
    waited=0
    while [ ! -e "$HOLD_DIR/release" ] && [ "$waited" -lt 1200 ]; do
        sleep 0.1
        waited=$((waited + 1))
    done
    ;;
esac
exec "$@"
"#;

#[test]
fn cleanup_waits_for_a_real_build_in_the_default_layout() -> Result<(), Box<dyn Error>> {
    cleanup_waits_for_a_real_build(Layout::Default)
}

#[test]
fn cleanup_waits_for_a_real_build_with_a_separate_build_directory() -> Result<(), Box<dyn Error>> {
    cleanup_waits_for_a_real_build(Layout::SeparateBuildDirectory)
}

fn cleanup_waits_for_a_real_build(layout: Layout) -> Result<(), Box<dyn Error>> {
    let project = Project::new(layout)?;
    // Several sessions, so the profile has a cache and, where rustc keeps
    // object files, superseded object sets.
    for revision in 1..=3 {
        project.edit_source(revision)?;
        project.build_to_completion()?;
    }
    let profile = project.profile_holding_the_cache()?;
    let planned = project.plan()?;
    let classes = delete_classes_under(&planned, &profile);
    assert!(
        classes.contains(&"incremental".to_owned()),
        "the plan must offer the cache in {}, found {classes:?}",
        profile.display()
    );
    // rustc keeps a crate's object files after linking only where the debug
    // information stays in them, which is the default on macOS.
    if cfg!(target_os = "macos") {
        assert!(
            classes.contains(&"superseded_objects".to_owned()),
            "the plan must offer superseded objects in {}, found {classes:?}",
            profile.display()
        );
    }

    project.edit_source(4)?;
    let build = project.start_held_build()?;
    let before = files_under(&profile)?;
    eprintln!(
        "{layout:?}: cache in {}; locks during the build: {:?}",
        profile.strip_prefix(&project.root)?.display(),
        project.lock_states()?
    );

    let during = execute_persisted_plan_apply(&planned, SystemTime::now())?;

    for entry in delete_entries_under(&planned, &during, &profile) {
        assert_eq!(
            entry.status,
            ApplyEntryStatus::SkipLocked,
            "deleted from a profile Cargo was building in: {entry:?}"
        );
    }
    let after = files_under(&profile)?;
    let missing = before
        .iter()
        .filter(|path| !after.contains(path))
        .collect::<Vec<_>>();
    assert!(missing.is_empty(), "removed during the build: {missing:?}");
    build.release_and_expect_success()?;

    // The same cleanup goes ahead once Cargo has finished, so the skip above
    // was Cargo's lock and not a profile that can never be locked.
    let idle_plan = project.plan()?;
    let idle = execute_persisted_plan_apply(&idle_plan, SystemTime::now())?;
    let idle_entries = delete_entries_under(&idle_plan, &idle, &profile);
    assert!(!idle_entries.is_empty());
    for entry in idle_entries {
        assert_eq!(entry.status, ApplyEntryStatus::Deleted, "{entry:?}");
    }
    project.edit_source(5)?;
    project.build_to_completion()?;
    Ok(())
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Layout {
    Default,
    SeparateBuildDirectory,
}

struct Project {
    root: PathBuf,
    hold_dir: PathBuf,
    cargo: PathBuf,
    rustc: PathBuf,
}

impl Project {
    fn new(layout: Layout) -> Result<Self, Box<dyn Error>> {
        let (cargo, rustc) = toolchain()?;
        let unique = SystemTime::now().duration_since(UNIX_EPOCH)?.as_nanos();
        let root = common::temp_root()?.join(format!(
            "cargo_reclaim_real_cargo_{layout:?}_{}_{unique}",
            std::process::id()
        ));
        disable_process_detection();
        let hold_dir = root.join("hold");
        fs::create_dir_all(root.join("src"))?;
        fs::create_dir_all(&hold_dir)?;
        fs::write(
            root.join("Cargo.toml"),
            format!(
                "[package]\nname = \"{CRATE}\"\nversion = \"0.1.0\"\nedition = \"2021\"\n\n[workspace]\n"
            ),
        )?;
        if layout == Layout::SeparateBuildDirectory {
            // A Cargo too old to know the key ignores it and uses one directory.
            fs::create_dir_all(root.join(".cargo"))?;
            fs::write(
                root.join(".cargo/config.toml"),
                format!(
                    "[build]\nbuild-dir = \"{}\"\n",
                    root.join("build-dir").display()
                ),
            )?;
        }
        let wrapper = hold_dir.join("rustc-wrapper.sh");
        fs::write(&wrapper, HOLDING_RUSTC_WRAPPER)?;
        make_executable(&wrapper)?;
        Ok(Self {
            root,
            hold_dir,
            cargo,
            rustc,
        })
    }

    fn edit_source(&self, revision: u32) -> Result<(), Box<dyn Error>> {
        let source = self.root.join("src/main.rs");
        fs::write(
            &source,
            format!("fn main() {{\n    println!(\"revision {revision}\");\n}}\n"),
        )?;
        // Cargo compares the source's time with the last build's. A time ahead
        // of the clock makes every build recompile, whatever the filesystem's
        // timestamp resolution.
        File::options()
            .write(true)
            .open(&source)?
            .set_modified(SystemTime::now() + Duration::from_secs(60))?;
        Ok(())
    }

    /// The toolchain's own binaries, not rustup's proxies, with nothing
    /// inherited that would move the output or change how the crate builds.
    fn cargo_build(&self) -> Command {
        let mut command = Command::new(&self.cargo);
        command.args(["build", "--offline"]).current_dir(&self.root);
        for (name, _) in std::env::vars_os() {
            let name_text = name.to_string_lossy();
            if ["CARGO_BUILD_", "CARGO_PROFILE_", "CARGO_TARGET_"]
                .iter()
                .any(|prefix| name_text.starts_with(prefix))
            {
                command.env_remove(&name);
            }
        }
        for name in [
            "RUSTFLAGS",
            "CARGO_ENCODED_RUSTFLAGS",
            "RUSTC_WORKSPACE_WRAPPER",
            "RUSTUP_TOOLCHAIN",
        ] {
            command.env_remove(name);
        }
        command
            .env("RUSTC", &self.rustc)
            .env("RUSTC_WRAPPER", self.hold_dir.join("rustc-wrapper.sh"))
            .env("HOLD_DIR", &self.hold_dir)
            .env("CARGO_HOME", self.root.join("cargo-home"))
            .env("CARGO_TARGET_DIR", self.root.join("target"))
            // CI turns incremental compilation off; the caches are the subject.
            .env("CARGO_INCREMENTAL", "1")
            .stdin(Stdio::null())
            .stdout(Stdio::null());
        command
    }

    fn build_to_completion(&self) -> Result<(), Box<dyn Error>> {
        File::create(self.hold_dir.join("release"))?;
        let output = self.cargo_build().output()?;
        assert!(
            output.status.success(),
            "cargo build failed: {}",
            String::from_utf8_lossy(&output.stderr)
        );
        Ok(())
    }

    /// Starts a build and returns once rustc for the crate has been reached,
    /// with Cargo waiting on it.
    fn start_held_build(&self) -> Result<HeldBuild, Box<dyn Error>> {
        let started = self.hold_dir.join("started");
        let release = self.hold_dir.join("release");
        let stderr = self.hold_dir.join("held-build.stderr");
        for marker in [&started, &release] {
            if marker.exists() {
                fs::remove_file(marker)?;
            }
        }
        let child = self.cargo_build().stderr(File::create(&stderr)?).spawn()?;
        let mut build = HeldBuild {
            child,
            release,
            stderr,
        };
        let deadline = Instant::now() + STEP_LIMIT;
        while !started.exists() {
            if let Some(status) = build.child.try_wait()? {
                return Err(format!(
                    "cargo build ended ({status}) before compiling the crate: {}",
                    build.stderr_text()
                )
                .into());
            }
            if Instant::now() > deadline {
                return Err("cargo build did not reach rustc in time".into());
            }
            std::thread::sleep(Duration::from_millis(20));
        }
        Ok(build)
    }

    /// The profile directory the crate's incremental cache was actually
    /// written to. Where that is depends on the Cargo version as well as on
    /// the configuration.
    fn profile_holding_the_cache(&self) -> Result<PathBuf, Box<dyn Error>> {
        let mut pending = vec![self.root.clone()];
        while let Some(directory) = pending.pop() {
            for entry in fs::read_dir(&directory)? {
                let entry = entry?;
                if !entry.file_type()?.is_dir() {
                    continue;
                }
                let is_crate_cache = entry
                    .file_name()
                    .to_string_lossy()
                    .starts_with(&format!("{CRATE}-"));
                if is_crate_cache && directory.ends_with("incremental") {
                    return Ok(directory
                        .parent()
                        .ok_or("the cache has no profile directory")?
                        .to_path_buf());
                }
                pending.push(entry.path());
            }
        }
        Err("the builds left no incremental cache".into())
    }

    fn plan(&self) -> Result<PersistedPlan, Box<dyn Error>> {
        let now = SystemTime::now();
        let plan = build_plan_from_roots_with_active_observation(
            [&self.root],
            PolicyKind::Conservative,
            &ScannerOptions::default(),
            &InventoryOptions::default(),
            &PlannerOptions::default(),
            &ActiveObservation::not_attempted(),
            now,
        )?;
        Ok(persist_plan(
            &plan,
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
        )?)
    }

    /// Every Cargo lock file in the project and how it is held right now, for
    /// the test's output. Probing takes a free lock only for an instant.
    fn lock_states(&self) -> Result<Vec<String>, Box<dyn Error>> {
        let mut states = Vec::new();
        for path in files_under(&self.root)? {
            let name = path.file_name().unwrap_or_default().to_string_lossy();
            if !(name.starts_with(".cargo-") && name.ends_with("lock")) {
                continue;
            }
            let file = File::options().read(true).write(true).open(&path)?;
            let state = if FileExt::try_lock_exclusive(&file).is_ok() {
                "free"
            } else if FileExt::try_lock_shared(&file).is_ok() {
                "shared"
            } else {
                "exclusive"
            };
            states.push(format!(
                "{}={state}",
                path.strip_prefix(&self.root)?.display()
            ));
        }
        Ok(states)
    }
}

impl Drop for Project {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.root);
    }
}

struct HeldBuild {
    child: Child,
    release: PathBuf,
    stderr: PathBuf,
}

impl HeldBuild {
    fn release_and_expect_success(mut self) -> Result<(), Box<dyn Error>> {
        File::create(&self.release)?;
        let status = self.child.wait()?;
        assert!(
            status.success(),
            "the build failed after cleanup ran beside it: {}",
            self.stderr_text()
        );
        Ok(())
    }

    fn stderr_text(&self) -> String {
        fs::read_to_string(&self.stderr).unwrap_or_default()
    }
}

impl Drop for HeldBuild {
    /// A failed assertion must not leave Cargo waiting on the wrapper.
    fn drop(&mut self) {
        let _ = File::create(&self.release);
        let _ = self.child.wait();
    }
}

/// `cargo` and `rustc` of one toolchain, by their real paths. The isolated
/// home hides rustup's settings, so its proxies could pick another toolchain.
fn toolchain() -> Result<(PathBuf, PathBuf), Box<dyn Error>> {
    let bin = match std::env::var_os(TOOLCHAIN_ENV) {
        Some(toolchain) => PathBuf::from(toolchain).join("bin"),
        None => {
            // Cargo names its own binary to the tests it runs.
            let cargo = std::env::var_os("CARGO").ok_or("CARGO is not set; run through cargo")?;
            PathBuf::from(cargo)
                .parent()
                .ok_or("CARGO has no parent directory")?
                .to_path_buf()
        }
    };
    let (cargo, rustc) = (bin.join("cargo"), bin.join("rustc"));
    for binary in [&cargo, &rustc] {
        if !binary.is_file() {
            return Err(format!(
                "{} not found; set {TOOLCHAIN_ENV} to a toolchain directory",
                binary.display()
            )
            .into());
        }
    }
    Ok((cargo, rustc))
}

/// Process detection would preserve the caches of a project with a running
/// Cargo before any lock is tried. It is switched off so the locks are what
/// these tests exercise.
fn disable_process_detection() {
    static DISABLED: Once = Once::new();
    DISABLED.call_once(|| {
        // SAFETY: the tests and the library access the environment only through
        // `std::env` and `std::process`, which synchronize with this call.
        unsafe { std::env::set_var(DISABLE_ACTIVE_PROCESS_DETECTION_ENV, "1") };
    });
}

fn make_executable(path: &Path) -> std::io::Result<()> {
    use std::os::unix::fs::PermissionsExt;
    fs::set_permissions(path, fs::Permissions::from_mode(0o755))
}

fn files_under(directory: &Path) -> std::io::Result<Vec<PathBuf>> {
    let mut files = Vec::new();
    let mut pending = vec![directory.to_path_buf()];
    while let Some(directory) = pending.pop() {
        for entry in fs::read_dir(&directory)? {
            let entry = entry?;
            if entry.file_type()?.is_dir() {
                pending.push(entry.path());
            } else {
                files.push(entry.path());
            }
        }
    }
    files.sort();
    Ok(files)
}

fn delete_classes_under(plan: &PersistedPlan, profile: &Path) -> Vec<String> {
    plan.body
        .plan
        .entries
        .iter()
        .filter(|entry| {
            entry.action == "delete" && Path::new(&entry.snapshot.path).starts_with(profile)
        })
        .map(|entry| entry.artifact_class.clone())
        .collect()
}

/// The apply results for the plan's delete entries inside `profile`.
fn delete_entries_under<'a>(
    plan: &PersistedPlan,
    report: &'a ApplyReport,
    profile: &Path,
) -> Vec<&'a cargo_reclaim::ApplyEntryResult> {
    plan.body
        .plan
        .entries
        .iter()
        .zip(&report.entries)
        .filter(|(planned, _)| {
            planned.action == "delete" && Path::new(&planned.snapshot.path).starts_with(profile)
        })
        .map(|(_, result)| result)
        .collect()
}
