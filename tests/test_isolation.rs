//! The tests exercise code that deletes build directories and prunes reports, so
//! they must never see the developer's own.

mod common;

use std::error::Error;
use std::fs;
use std::path::{Path, PathBuf};

#[test]
fn fixtures_detach_the_process_from_the_developers_directories() -> Result<(), Box<dyn Error>> {
    let temp_root = common::temp_root()?;

    for name in [
        "CARGO_TARGET_DIR",
        "CARGO_BUILD_TARGET_DIR",
        "CARGO_BUILD_BUILD_DIR",
    ] {
        assert_eq!(std::env::var_os(name), None, "{name} is still set");
    }
    for name in ["HOME", "USERPROFILE", "LOCALAPPDATA", "CARGO_HOME"] {
        let value = PathBuf::from(std::env::var_os(name).ok_or(name)?);
        assert!(
            value.starts_with(std::env::temp_dir()) || value.starts_with(&temp_root),
            "{name} is outside the temporary directory: {}",
            value.display()
        );
    }
    Ok(())
}

#[test]
fn every_integration_test_creates_fixtures_through_the_isolated_root() -> Result<(), Box<dyn Error>>
{
    let tests = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests");
    let this_file = Path::new(file!()).file_name();
    let mut offenders = Vec::new();
    for entry in fs::read_dir(tests)? {
        let path = entry?.path();
        if path.extension().is_some_and(|extension| extension == "rs")
            && path.file_name() != this_file
            && fs::read_to_string(&path)?.contains("temp_dir()")
        {
            offenders.push(path);
        }
    }
    assert!(
        offenders.is_empty(),
        "use common::temp_root() instead of std::env::temp_dir() in {offenders:?}"
    );
    Ok(())
}
