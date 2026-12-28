use std::path::PathBuf;

use crate::error::ReclaimResult;
use crate::inventory::{InventoryOptions, measure_target_size};
use crate::scanner::{ScanItem, ScannerOptions, TargetCandidateKind, scan_roots};

use super::WatcherObservedTarget;

/// The sizes of the Cargo targets under some roots, for a size limit.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct ObservedTargetSizes {
    pub targets: Vec<WatcherObservedTarget>,
    /// Targets whose size could not be read. They take no part in the limit.
    pub unmeasured: Vec<UnmeasuredTarget>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UnmeasuredTarget {
    pub path: PathBuf,
    pub problem: String,
}

impl ObservedTargetSizes {
    /// One line naming the targets left out of the limit, or `None` when every
    /// target was measured.
    pub fn unmeasured_problem(&self) -> Option<String> {
        let first = self.unmeasured.first()?;
        let others = match self.unmeasured.len() - 1 {
            0 => String::new(),
            count => format!(" (and {count} more)"),
        };
        Some(format!(
            "{} could not be measured and was left out of the max_target_size check: {}{others}",
            first.path.display(),
            first.problem
        ))
    }
}

/// Measure every Cargo target under `roots`. One target that cannot be read
/// does not hide the others: it is listed in `unmeasured` instead.
pub fn observe_target_sizes(
    roots: &[PathBuf],
    scanner_options: &ScannerOptions,
    inventory_options: &InventoryOptions,
) -> ReclaimResult<ObservedTargetSizes> {
    let mut observed = ObservedTargetSizes::default();
    for item in scan_roots(roots.iter().cloned(), scanner_options)? {
        let ScanItem::TargetCandidate(candidate) = item else {
            continue;
        };
        if candidate.kind != TargetCandidateKind::CargoTargetDir {
            continue;
        }
        match measure_target_size(&candidate.path, inventory_options) {
            Ok(size_bytes) => observed.targets.push(WatcherObservedTarget {
                path: candidate.path,
                size_bytes,
            }),
            Err(error) => observed.unmeasured.push(UnmeasuredTarget {
                path: candidate.path,
                problem: error.to_string(),
            }),
        }
    }
    Ok(observed)
}
