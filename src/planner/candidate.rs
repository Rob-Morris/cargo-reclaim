use std::time::SystemTime;

use crate::model::{ArtifactClass, PathSnapshot, TargetEvidence};

use super::TargetContext;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PlannerCandidate {
    pub snapshot: PathSnapshot,
    pub artifact_class: ArtifactClass,
    pub evidence: TargetEvidence,
    pub target_context: Option<TargetContext>,
    /// Newest write known anywhere in the target this candidate belongs to.
    /// A build writes into its target continuously, so this is a race-free signal
    /// that the target has an active build — one the point-in-time process scan
    /// can miss. Set once per target after all candidates are collected; `None`
    /// for direct callers that plan a candidate without a target-wide walk.
    /// The walk stops at the first write inside the keep window and records the
    /// planning time, which is all the planner needs.
    pub target_newest_modified: Option<SystemTime>,
    /// Why the target could not be checked for recent writes. Apply refuses a
    /// target it cannot check, so the planner does not offer it.
    pub target_write_error: Option<String>,
    /// Newest write inside the candidate, for a directory measured as a whole
    /// such as an incremental cache. It is part of the candidate's own age:
    /// apply refuses a cache with a recent descendant even when a disruptive
    /// trigger waives the target-wide protection.
    pub newest_write: Option<SystemTime>,
    /// The candidate is deleted only under the profile's Cargo locks and the
    /// profile has no lock file, so apply always refuses it.
    pub cargo_lock_missing: bool,
}

impl PlannerCandidate {
    pub fn new(
        snapshot: PathSnapshot,
        artifact_class: ArtifactClass,
        evidence: TargetEvidence,
    ) -> Self {
        Self {
            snapshot,
            artifact_class,
            evidence,
            target_context: None,
            target_newest_modified: None,
            target_write_error: None,
            newest_write: None,
            cargo_lock_missing: false,
        }
    }

    pub fn with_target_context(mut self, target_context: TargetContext) -> Self {
        self.target_context = Some(target_context);
        self
    }
}
