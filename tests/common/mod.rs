// Each integration test is its own crate and uses only some of these helpers.
#![allow(dead_code)]

use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::Once;

use cargo_reclaim::DISABLE_ACTIVE_PROCESS_DETECTION_ENV;

/// The parent directory for a test's fixture.
///
/// Use this instead of `std::env::temp_dir()`. It first detaches the test
/// process from the developer's own Cargo and cargo-reclaim directories, which
/// tests would otherwise delete from. `tests/test_isolation.rs` enforces it.
pub fn temp_root() -> std::io::Result<PathBuf> {
    isolate_environment();
    std::env::temp_dir().canonicalize()
}

/// Leave the lock file Cargo creates when it builds into `profile`. Apply
/// deletes caches and object sets only from a profile that has one.
pub fn leave_cargo_lock(profile: &Path) -> std::io::Result<()> {
    std::fs::create_dir_all(profile)?;
    std::fs::write(profile.join(".cargo-lock"), b"")
}

/// Commands started by a test inherit the isolated environment. This also gives
/// the command a home inside the fixture, so its state is removed with it.
pub fn cargo_reclaim_command(isolation_root: &Path) -> Command {
    isolate_environment();
    let mut command = Command::new(env!("CARGO_BIN_EXE_cargo-reclaim"));
    let home = isolation_root.join("home");
    command.env("HOME", &home);
    command.env("USERPROFILE", &home);
    command.env("LOCALAPPDATA", home.join("AppData/Local"));
    command.env("CARGO_HOME", isolation_root.join("cargo-home"));
    command.env(DISABLE_ACTIVE_PROCESS_DETECTION_ENV, "1");
    command
}

/// The scanner treats `CARGO_TARGET_DIR` as an output of every project it finds,
/// so an inherited value puts the developer's build directory in a test's plan.
/// `HOME` decides where reports are written and pruned.
fn isolate_environment() {
    static ISOLATED: Once = Once::new();
    ISOLATED.call_once(|| {
        let home =
            std::env::temp_dir().join(format!("cargo_reclaim_test_home_{}", std::process::id()));
        // rustup finds the installed toolchains through the real home.
        let rustup_home = std::env::var_os("RUSTUP_HOME").or_else(|| {
            let real_home = std::env::var_os("HOME").or_else(|| std::env::var_os("USERPROFILE"))?;
            Some(PathBuf::from(real_home).join(".rustup").into_os_string())
        });
        // SAFETY: the tests and the library access the environment only through
        // `std::env` and `std::process`, which synchronize with these calls.
        unsafe {
            if let Some(rustup_home) = rustup_home {
                std::env::set_var("RUSTUP_HOME", rustup_home);
            }
            std::env::set_var("HOME", &home);
            std::env::set_var("USERPROFILE", &home);
            std::env::set_var("LOCALAPPDATA", home.join("AppData/Local"));
            std::env::set_var("CARGO_HOME", home.join(".cargo"));
            for name in [
                "CARGO_TARGET_DIR",
                "CARGO_BUILD_TARGET_DIR",
                "CARGO_BUILD_BUILD_DIR",
            ] {
                std::env::remove_var(name);
            }
        }
    });
}
