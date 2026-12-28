use std::collections::HashSet;
use std::path::{Path, PathBuf};
use std::time::SystemTime;

use crate::active_process::{ActiveObservationProvider, ActiveObservationScope};
use crate::error::{ReclaimError, ReclaimResult};
use crate::inventory::snapshot_path;
use crate::inventory::{InventoryOptions, planner_candidates_from_target_root_with_context};
use crate::inventory::{
    append_fingerprint_group_candidates, append_stale_deps_candidates,
    append_stale_incremental_candidates,
};
use crate::model::{ArtifactClass, Plan, PlanInput, PlanSkip, PlanSkipReason};
use crate::path_safety::comparable;
use crate::planner::{
    ActiveObservation, PlannerCandidate, PlannerOptions, TargetContext, WholeTargetMode,
    build_plan_with_active_observation,
};
use crate::policy::PolicyKind;
use crate::scanner::{
    ScanItem, ScanSkip, ScanSkipReason, ScannerOptions, TargetCandidateKind, scan_roots,
};

pub struct BuildPlanFromScanItemsRequest<'a, I> {
    pub input: PlanInput,
    pub policy: PolicyKind,
    pub items: I,
    pub scanner_options: &'a ScannerOptions,
    pub inventory_options: &'a InventoryOptions,
    pub planner_options: &'a PlannerOptions,
    pub active_observation: &'a ActiveObservation,
    pub now: SystemTime,
}

pub struct BuildPlanFromScanItemsWithProviderRequest<'a, I, P> {
    pub input: PlanInput,
    pub policy: PolicyKind,
    pub items: I,
    pub scanner_options: &'a ScannerOptions,
    pub inventory_options: &'a InventoryOptions,
    pub planner_options: &'a PlannerOptions,
    pub active_observation_provider: &'a P,
    pub now: SystemTime,
}

pub fn build_plan_from_roots(
    roots: impl IntoIterator<Item = impl Into<PathBuf>>,
    policy: PolicyKind,
    scanner_options: &ScannerOptions,
    inventory_options: &InventoryOptions,
) -> ReclaimResult<Plan> {
    build_plan_from_roots_with_active_observation(
        roots,
        policy,
        scanner_options,
        inventory_options,
        &PlannerOptions::default(),
        &ActiveObservation::not_attempted(),
        SystemTime::now(),
    )
}

pub fn build_plan_from_roots_with_active_observation(
    roots: impl IntoIterator<Item = impl Into<PathBuf>>,
    policy: PolicyKind,
    scanner_options: &ScannerOptions,
    inventory_options: &InventoryOptions,
    planner_options: &PlannerOptions,
    active_observation: &ActiveObservation,
    now: SystemTime,
) -> ReclaimResult<Plan> {
    let roots = roots.into_iter().map(Into::into).collect::<Vec<_>>();
    let input = PlanInput::new(roots.clone())?;
    let items = scan_roots(roots, scanner_options)?;

    build_plan_from_scan_items_with_active_observation(BuildPlanFromScanItemsRequest {
        input,
        policy,
        items,
        scanner_options,
        inventory_options,
        planner_options,
        active_observation,
        now,
    })
}

pub fn build_plan_from_roots_with_options(
    roots: impl IntoIterator<Item = impl Into<PathBuf>>,
    policy: PolicyKind,
    scanner_options: &ScannerOptions,
    inventory_options: &InventoryOptions,
    planner_options: &PlannerOptions,
    now: SystemTime,
) -> ReclaimResult<Plan> {
    build_plan_from_roots_with_active_observation(
        roots,
        policy,
        scanner_options,
        inventory_options,
        planner_options,
        &ActiveObservation::not_attempted(),
        now,
    )
}

pub fn build_plan_from_roots_with_active_observation_provider(
    roots: impl IntoIterator<Item = impl Into<PathBuf>>,
    policy: PolicyKind,
    scanner_options: &ScannerOptions,
    inventory_options: &InventoryOptions,
    planner_options: &PlannerOptions,
    active_observation_provider: &impl ActiveObservationProvider,
    now: SystemTime,
) -> ReclaimResult<Plan> {
    let roots = roots.into_iter().map(Into::into).collect::<Vec<_>>();
    let input = PlanInput::new(roots.clone())?;
    let items = scan_roots(roots, scanner_options)?;
    let active_observation =
        active_observation_provider.observe(&active_observation_scope_from_scan_items(&items));

    build_plan_from_scan_items_with_active_observation_impl(BuildPlanFromScanItemsActiveRequest {
        input,
        policy,
        items,
        scanner_options,
        inventory_options,
        planner_options,
        active_observation: &active_observation,
        now,
    })
}

pub fn build_plan_from_scan_items_with_active_observation_provider<I, P>(
    request: BuildPlanFromScanItemsWithProviderRequest<'_, I, P>,
) -> ReclaimResult<Plan>
where
    I: IntoIterator<Item = ScanItem>,
    P: ActiveObservationProvider,
{
    let BuildPlanFromScanItemsWithProviderRequest {
        input,
        policy,
        items,
        scanner_options,
        inventory_options,
        planner_options,
        active_observation_provider,
        now,
    } = request;
    let items = items.into_iter().collect::<Vec<_>>();
    let scope = active_observation_scope_from_scan_items(&items);
    let active_observation = active_observation_provider.observe(&scope);

    build_plan_from_scan_items_with_active_observation_impl(BuildPlanFromScanItemsActiveRequest {
        input,
        policy,
        items,
        scanner_options,
        inventory_options,
        planner_options,
        active_observation: &active_observation,
        now,
    })
}

pub fn build_plan_from_scan_items(
    input: PlanInput,
    policy: PolicyKind,
    items: impl IntoIterator<Item = ScanItem>,
    scanner_options: &ScannerOptions,
    inventory_options: &InventoryOptions,
) -> ReclaimResult<Plan> {
    let planner_options = PlannerOptions::default();
    let active_observation = ActiveObservation::not_attempted();

    build_plan_from_scan_items_with_active_observation(BuildPlanFromScanItemsRequest {
        input,
        policy,
        items,
        scanner_options,
        inventory_options,
        planner_options: &planner_options,
        active_observation: &active_observation,
        now: SystemTime::now(),
    })
}

pub fn build_plan_from_scan_items_with_options(
    input: PlanInput,
    policy: PolicyKind,
    items: impl IntoIterator<Item = ScanItem>,
    scanner_options: &ScannerOptions,
    inventory_options: &InventoryOptions,
    planner_options: &PlannerOptions,
    now: SystemTime,
) -> ReclaimResult<Plan> {
    let active_observation = ActiveObservation::not_attempted();

    build_plan_from_scan_items_with_active_observation(BuildPlanFromScanItemsRequest {
        input,
        policy,
        items,
        scanner_options,
        inventory_options,
        planner_options,
        active_observation: &active_observation,
        now,
    })
}

pub fn active_observation_scope_from_scan_items(items: &[ScanItem]) -> ActiveObservationScope {
    ActiveObservationScope::from_target_contexts(items.iter().filter_map(|item| {
        let ScanItem::TargetCandidate(target_candidate) = item else {
            return None;
        };
        target_candidate.target_context.clone()
    }))
}

pub fn build_plan_from_scan_items_with_active_observation<I>(
    request: BuildPlanFromScanItemsRequest<'_, I>,
) -> ReclaimResult<Plan>
where
    I: IntoIterator<Item = ScanItem>,
{
    let BuildPlanFromScanItemsRequest {
        input,
        policy,
        items,
        scanner_options,
        inventory_options,
        planner_options,
        active_observation,
        now,
    } = request;
    build_plan_from_scan_items_with_active_observation_impl(BuildPlanFromScanItemsActiveRequest {
        input,
        policy,
        items: items.into_iter().collect::<Vec<_>>(),
        scanner_options,
        inventory_options,
        planner_options,
        active_observation,
        now,
    })
}

struct BuildPlanFromScanItemsActiveRequest<'a> {
    input: PlanInput,
    policy: PolicyKind,
    items: Vec<ScanItem>,
    scanner_options: &'a ScannerOptions,
    inventory_options: &'a InventoryOptions,
    planner_options: &'a PlannerOptions,
    active_observation: &'a ActiveObservation,
    now: SystemTime,
}

fn build_plan_from_scan_items_with_active_observation_impl(
    request: BuildPlanFromScanItemsActiveRequest<'_>,
) -> ReclaimResult<Plan> {
    let BuildPlanFromScanItemsActiveRequest {
        input,
        policy,
        items,
        scanner_options,
        inventory_options,
        planner_options,
        active_observation,
        now,
    } = request;
    let mut seen_target_roots = HashSet::new();
    let mut targets = Vec::new();
    let mut skipped_paths = Vec::new();
    let scanner_skipped_paths = &scanner_options.skipped_paths;

    for item in items {
        let target_candidate = match item {
            ScanItem::TargetCandidate(target_candidate) => target_candidate,
            ScanItem::Skipped(skip) => {
                skipped_paths.push(plan_skip_from_scan_skip(skip)?);
                continue;
            }
            ScanItem::CargoProject(_) => continue,
        };

        if target_candidate.kind != TargetCandidateKind::CargoTargetDir {
            continue;
        }

        let Some(evidence) = target_candidate.evidence else {
            continue;
        };
        if evidence.is_weak_name_only() && !scanner_options.allow_name_only_targets {
            continue;
        }

        if !seen_target_roots.insert(target_candidate.path.clone()) {
            continue;
        }

        let target_context = target_candidate
            .target_context
            .unwrap_or_else(|| TargetContext::new(&target_candidate.path));
        let mut inventory_options = inventory_options.clone();
        inventory_options
            .skipped_paths
            .extend(scanner_skipped_paths.iter().cloned());

        if policy == PolicyKind::Conservative
            && planner_options.whole_target_mode == WholeTargetMode::Off
        {
            // A target's caches come before its object groups, as apply
            // works through them.
            let mut target_candidates = or_skip_target(
                crate::inventory::incremental_candidates(
                    &target_candidate.path,
                    &evidence,
                    &target_context,
                    &inventory_options,
                ),
                &mut skipped_paths,
            )?
            .unwrap_or_default();
            if let Some(groups) = or_skip_target(
                crate::inventory::superseded_object_groups(
                    &target_candidate.path,
                    &evidence,
                    &target_context,
                    &inventory_options,
                ),
                &mut skipped_paths,
            )? {
                target_candidates.extend(groups.into_iter().map(|group| group.candidate));
            }
            crate::inventory::note_apply_checks(
                &mut target_candidates,
                &target_candidate.path,
                &inventory_options.skipped_paths,
                planner_options,
                now,
            );
            targets.push((target_candidate.path, target_candidates));
            continue;
        }

        if planner_options.whole_target_mode == WholeTargetMode::Off
            || has_skipped_descendant(&target_candidate.path, &inventory_options)
        {
            let Some(mut target_candidates) = or_skip_target(
                planner_candidates_from_target_root_with_context(
                    &target_candidate.path,
                    evidence.clone(),
                    target_context.clone(),
                    &inventory_options,
                ),
                &mut skipped_paths,
            )?
            else {
                continue;
            };
            let appended = append_fingerprint_group_candidates(
                &target_candidate.path,
                &evidence,
                &target_context,
                &inventory_options,
                &planner_options.keep_rustc_hashes,
                &mut target_candidates,
            )
            .and_then(|()| {
                append_stale_deps_candidates(
                    &target_candidate.path,
                    &evidence,
                    &target_context,
                    &inventory_options,
                    &planner_options.keep_rustc_hashes,
                    &mut target_candidates,
                )
            })
            .and_then(|()| {
                append_stale_incremental_candidates(
                    &target_candidate.path,
                    &evidence,
                    &target_context,
                    &inventory_options,
                    &mut target_candidates,
                )
            })
            .and_then(|()| {
                crate::inventory::append_superseded_object_candidates(
                    &target_candidate.path,
                    &evidence,
                    &target_context,
                    &inventory_options,
                    &mut target_candidates,
                )
            });
            if or_skip_target(appended, &mut skipped_paths)?.is_none() {
                continue;
            }
            crate::inventory::note_apply_checks(
                &mut target_candidates,
                &target_candidate.path,
                &inventory_options.skipped_paths,
                planner_options,
                now,
            );
            targets.push((target_candidate.path, target_candidates));
        } else {
            let Some(snapshot) = or_skip_target(
                snapshot_path(&target_candidate.path, &inventory_options),
                &mut skipped_paths,
            )?
            else {
                continue;
            };
            let mut whole_target =
                [
                    PlannerCandidate::new(snapshot, ArtifactClass::WholeTarget, evidence)
                        .with_target_context(target_context),
                ];
            crate::inventory::note_apply_checks(
                &mut whole_target,
                &target_candidate.path,
                &inventory_options.skipped_paths,
                planner_options,
                now,
            );
            targets.push((target_candidate.path, whole_target.into()));
        }
    }

    let plan = build_plan_with_active_observation(
        input,
        policy,
        without_paths_of_nested_targets(targets),
        planner_options,
        active_observation,
        now,
    )?;
    Ok(Plan::with_skipped_paths(
        plan.input,
        plan.entries,
        skipped_paths,
    ))
}

/// A target can sit inside another: `cargo llvm-cov` builds into
/// `target/llvm-cov-target`. The scan finds it as a target, and the outer
/// target's inventory reads the same directory as one of its profiles, so its
/// paths are listed twice. Apply can delete a path once, and a reclaim budget
/// must not count it twice, so the outer target's copy is dropped and the
/// nested target, which was inventoried from its own root, keeps the path.
fn without_paths_of_nested_targets(
    targets: Vec<(PathBuf, Vec<PlannerCandidate>)>,
) -> Vec<PlannerCandidate> {
    let roots = targets
        .iter()
        .map(|(root, _)| comparable(root))
        .collect::<Vec<_>>();
    let nested_paths = roots
        .iter()
        .map(|outer| {
            targets
                .iter()
                .zip(&roots)
                .filter(|(_, root)| *root != outer && root.starts_with(outer))
                .flat_map(|((_, candidates), _)| candidates)
                .map(|candidate| comparable(&candidate.snapshot.path))
                .collect::<HashSet<_>>()
        })
        .collect::<Vec<_>>();
    targets
        .into_iter()
        .zip(nested_paths)
        .flat_map(|((_, candidates), nested_paths)| {
            candidates.into_iter().filter(move |candidate| {
                nested_paths.is_empty()
                    || !nested_paths.contains(&comparable(&candidate.snapshot.path))
            })
        })
        .collect()
}

/// One target that cannot be read must not stop the plan for every other
/// target. Its failure is recorded as a skipped path and `None` is returned.
/// Errors that are not about reading the target still fail the plan.
fn or_skip_target<T>(
    result: ReclaimResult<T>,
    skipped_paths: &mut Vec<PlanSkip>,
) -> ReclaimResult<Option<T>> {
    let error = match result {
        Ok(value) => return Ok(Some(value)),
        Err(error) => error,
    };
    let (path, reason, message) = match &error {
        ReclaimError::MissingInventoryPath { path } => (
            path,
            PlanSkipReason::VanishedDuringInventory,
            "path vanished while building the cleanup plan; this usually means an active build changed target contents".to_string(),
        ),
        ReclaimError::InventoryRead { path, .. }
        | ReclaimError::InventorySymlinkNotFollowed { path } => {
            (path, PlanSkipReason::ReadError, error.to_string())
        }
        _ => return Err(error),
    };
    skipped_paths.push(PlanSkip::new(path.clone(), reason, Some(message))?);
    Ok(None)
}

fn plan_skip_from_scan_skip(skip: ScanSkip) -> ReclaimResult<PlanSkip> {
    let (reason, message) = match skip.reason {
        ScanSkipReason::DefaultIgnoredDir => (PlanSkipReason::DefaultIgnoredDir, None),
        ScanSkipReason::ConfiguredIgnoredPath => (PlanSkipReason::ConfiguredIgnoredPath, None),
        ScanSkipReason::SymlinkNotFollowed => (PlanSkipReason::SymlinkNotFollowed, None),
        ScanSkipReason::CrossFilesystem => (PlanSkipReason::CrossFilesystem, None),
        ScanSkipReason::WeakNameOnlySuppressed => (PlanSkipReason::WeakNameOnlySuppressed, None),
        ScanSkipReason::AlreadyVisited => (PlanSkipReason::AlreadyVisited, None),
        ScanSkipReason::CargoConfigUnsupported { message } => {
            (PlanSkipReason::CargoConfigUnsupported, Some(message))
        }
        ScanSkipReason::CargoConfigProblem { message } => {
            (PlanSkipReason::CargoConfigProblem, Some(message))
        }
        ScanSkipReason::ReadError { message } => (PlanSkipReason::ReadError, Some(message)),
    };

    PlanSkip::new(skip.path, reason, message)
}

fn has_skipped_descendant(target_root: &Path, inventory_options: &InventoryOptions) -> bool {
    let target_root = comparable(target_root);
    inventory_options.skipped_paths.iter().any(|skipped| {
        let skipped = comparable(skipped);
        skipped != target_root && skipped.starts_with(&target_root)
    })
}
