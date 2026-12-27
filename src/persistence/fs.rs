use std::fs;
use std::path::{Path, PathBuf};

use super::document::PersistedPlan;
use super::document_kind::deserialize_plan_document;
use super::error::{PlanPersistenceError, PlanPersistenceResult};

pub fn save_plan_to_path(
    path: impl AsRef<Path>,
    document: &PersistedPlan,
) -> PlanPersistenceResult<()> {
    let path = path.as_ref();
    let temp_path = temp_sibling_path(path);
    // Compact, not pretty: indentation was a quarter of a large plan's bytes, and
    // the file is machine-revalidated rather than hand-read (`edit-plan` and `--json`
    // are the human-facing paths).
    let bytes = serde_json::to_vec(document)?;

    let saved = fs::write(&temp_path, bytes)
        .map_err(|error| io_error(&temp_path, error))
        .and_then(|()| fs::rename(&temp_path, path).map_err(|error| io_error(path, error)));
    // A failed save must not leave a file as large as the plan behind.
    if saved.is_err() {
        let _ = fs::remove_file(&temp_path);
    }
    saved
}

pub fn load_plan_from_path(path: impl AsRef<Path>) -> PlanPersistenceResult<PersistedPlan> {
    let path = path.as_ref();
    let bytes = fs::read(path).map_err(|error| io_error(path, error))?;
    deserialize_plan_document(path, &bytes, "plan")
}

// The two functions below are one rule: the name a save writes to first, and how
// retention recognises that name when an interrupted save left it behind.
const TEMP_PREFIX: &str = ".";
const TEMP_SUFFIX: &str = ".tmp";

fn temp_sibling_path(path: &Path) -> PathBuf {
    let file_name = path
        .file_name()
        .map(|file_name| file_name.to_string_lossy().to_string())
        .unwrap_or_else(|| "plan".to_string());
    path.with_file_name(format!("{TEMP_PREFIX}{file_name}{TEMP_SUFFIX}"))
}

/// Whether `path` is the temporary file of a save to a `.json` plan.
pub(crate) fn is_plan_temp_file(path: &Path) -> bool {
    path.file_name()
        .and_then(|name| name.to_str())
        .and_then(|name| name.strip_prefix(TEMP_PREFIX)?.strip_suffix(TEMP_SUFFIX))
        .is_some_and(|plan_name| plan_name.ends_with(".json"))
}

fn io_error(path: &Path, error: std::io::Error) -> PlanPersistenceError {
    PlanPersistenceError::Io {
        path: path.to_path_buf(),
        message: error.to_string(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_temporary_name_of_a_plan_is_recognised_and_the_plan_is_not() {
        for plan in ["plans/cargo-reclaim-20260101T000000Z.json", "plan.json"] {
            let plan = Path::new(plan);
            assert!(is_plan_temp_file(&temp_sibling_path(plan)), "{plan:?}");
            assert!(!is_plan_temp_file(plan), "{plan:?}");
        }
        assert!(!is_plan_temp_file(Path::new("plans/.hidden.json")));
        assert!(!is_plan_temp_file(Path::new("plans/runs.jsonl.tmp")));
        assert!(!is_plan_temp_file(&temp_sibling_path(Path::new(
            "notes.txt"
        ))));
    }
}
