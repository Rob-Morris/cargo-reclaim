# Changelog

All notable changes to cargo-reclaim will be documented in this file.

Format follows [Keep a Changelog](https://keepachangelog.com/en/1.1.0/). cargo-reclaim uses [Semantic Versioning](https://semver.org/spec/v2.0.0.html).

---

## [Unreleased]

### Added

- `superseded_objects`: a new artifact class for the object sets that earlier incremental compilations leave behind (`<crate>-<hash>.<unit>.<session>.rcgu.o`). Every recompile writes a new set and nothing removes the old ones, which on a busy project is most of the target. The class is removable under `conservative` and every broader deleting policy, in both the old `deps/` layout and Cargo's unit layout (`build/<package>/<hash>/out/`). A plan carries one entry per directory, not one per file. A set is kept when it holds the most recently compiled object, when a linked output of the crate beside it names it, or when every object in it is a hard link to a kept object. Nothing is reported for a crate whose linked output cannot be read, is a symlink, or is missing from the directory, as it is after a link that failed: the earlier program may still name the earlier set. A binary left where Cargo linked it keeps its debug information; a copy of an older build kept elsewhere can lose it on macOS once a later build supersedes its objects (see [Cleanup policies](docs/policies.md)). Requires Unix; other platforms report nothing for this class.
- Superseded-object apply holds the profile's Cargo locks through revalidation and deletion, re-derives the superseded files under the lock, and deletes only when they match the plan exactly. A busy profile is `skip_locked`. Because of the lock and the keep rule, this class alone is exempt from the target-wide process and recent-write protections, so it is reclaimed in projects under active development.
- `build_units`: a preserved class for `build/<package>` directories in Cargo's unit layout. Layout detection is adapted from Li0k's fork (commit `dfa63a7`).
- Incremental-cache apply on Unix and Windows coordinates with Cargo's native profile locks, reports busy/uninspectable scopes as `skip_locked`, and rechecks descendant age while holding them. It takes both `.cargo-lock` and `.cargo-build-lock`, because Cargo 1.97 and later exclude builds with the second, and with a separate `build.build-dir` leave only the second beside the caches. A profile with neither file is `skip_locked` and no lock file is created there. A redirected path or a target that became active after planning is reported as `skip_stale_plan` before the lock is touched. Ordinary Cargo commands need no agent wrapper.
- `[[background.retention]]` selects shorter cache retention windows under explicit disk-pressure thresholds within a single cleanup cadence. Run logs record the effective window. A tier can only shorten the normal keep window, so a config with tiers but no keep window, or with a tier longer than it, is rejected when it loads. When free disk space cannot be read the run keeps the normal window and `scheduler service status` reports the problem.

### Changed

- A reclaim budget (`target_size_goal`, `target_free_disk`) no longer limits `superseded_objects`. Deleting them costs no rebuild, so every planned group is deleted; their bytes count towards the budget and the other classes are taken only for the remainder. Previously a run slightly short of its free-disk goal deleted only that much of them and preserved the rest.
- Run log records count skipped paths by reason in `skipped_path_counts` and list in `skipped_projects` only the paths that signal a problem: `cargo_config_unsupported`, `cargo_config_problem`, `read_error` and `vanished_during_inventory`. The skip information is written once per run, in `plan_built`, and no longer repeated in `apply_completed`. Listing every ignored directory and unfollowed symlink made each of the two records about 150 KB on a machine with many projects. The schema version is unchanged and earlier records still load.
- Sizes count each hard-linked file once. rustc links every object between the incremental cache and the output directory, so target sizes in `list`, in `max_target_size` triggers and in run logs were roughly double the disk actually used. Directory candidates and `deleted_bytes` now report what deletion releases: a file that keeps a link elsewhere is not counted. A single-file entry still records the file's length, which apply uses to detect a changed file. Non-Unix platforms count every directory entry, as before.
- Conservative filesystem planning measures aggregate incremental caches and superseded object sets without dependency/fingerprint inventory or installed-toolchain hash resolution. Executables, test binaries and other compiled outputs remain outside this automatic cleanup path. With a keep window set, planning under every policy preserves what apply would refuse because the target has a write inside the window, by the rule apply already used, so a budgeted run no longer spends its goal on those entries. `balanced` and the broader policies judged a target by the times of the paths they listed and missed a write below them; a whole target was judged by its own directory time. When the target cannot be checked the entry's reason says why.
- No policy deletes the `tmp` or `sqlx-tmp` directories of a target any more; `conservative`, `balanced` and the broader policies did. Cargo creates `target/tmp` only when it compiles an integration test or benchmark, so deleting it made a test that was already built fail when it wrote to `CARGO_TARGET_TMPDIR`. Apply refuses a `tmp` entry as `skip_stale_plan`, so a plan saved by an earlier version, or edited to select the entry, does not delete it either. Whole-target deletion still removes them.
- `apply` scans the roots and lists processes only when an entry needs the target-activity recheck. A plan that holds only superseded objects no longer pays for it.
- The keep window protects a write whose age equals the window at apply as well as at planning. Apply previously deleted an incremental cache at exactly that age.
- Symlink-ancestor rejection accepts the macOS system aliases `/var` and `/tmp` while they resolve to `/private`, in one rule shared by saved-plan revalidation and Cargo lock acquisition.

### Fixed

- A `--skip` path (or config `skip`) inside a directory that is deleted whole is now honored under `balanced`, `aggressive`, `sweep` and `custom`. The directory was planned and deleted together with the skipped path. A directory candidate that holds a skipped path is no longer offered, whether it is an incremental cache, `.fingerprint`, build-script output, a stale incremental session or unit, or a hash-grouped intermediate directory.

- The scheduler service no longer exits when a trigger's limiter cannot be evaluated. With `max_target_size` set, every cycle measures every target before it plans, and one unreadable directory, or a file a build removed during the measurement, ended the service before it wrote a run record; the service manager then restarted it into the same failure. A target that cannot be measured is now left out of the size check and named in `scheduler service status`, and a file that vanishes while it is measured is ignored. Any other failure to evaluate a limiter, such as free disk space that cannot be read for `min_free_disk`, fails that one cycle: the service records it and waits for the trigger's next turn. `scheduler run` measures targets with the same code and prints a warning for one it cannot measure.

- One target that cannot be read no longer stops a whole plan. A read error while inventorying a target is recorded as a `read_error` skipped path, and the other targets are planned. A symlink inside an incremental cache is measured as the link instead of failing the plan. A path that vanishes between planning and saving no longer fails the save: its entry is saved without a fingerprint, which apply refuses.

- State retention removes temporary plan files left by interrupted writes. They were never cleaned up, and each could be as large as a whole plan. A save that fails now removes its own temporary file.
- The terminal summary of `apply` lists `skip_locked` entries. They were counted with the preserved entries, so a run that reclaimed less because a build held the lock did not say which caches it left.
- `balanced`, `aggressive`, `sweep` and `custom` classified every `build/<package>` directory as `build_scripts` and planned it for deletion. In Cargo's unit layout that directory holds the package's compiled outputs, so a plan deleted compiled dependencies. Those directories are now preserved, and apply refuses a saved `build_scripts` entry whose directory holds build units. Old-layout build-script output stays removable, and whole-target deletion is unchanged.
- Aggregate incremental-cache inventory honors equivalent configured descendant skip paths containing `..`, preserving the entire skipped cache.
- A `--skip` or `--ignore` path (or config `skip` and `ignore`) is honored when it is absolute and the scan root is relative, or the reverse. The two were compared as written, so `cargo reclaim plan . --skip /work/project/target/debug/deps` skipped nothing and the path was planned for deletion. Both are now compared as absolute paths. Displayed, saved and logged paths are unchanged.
- A plan no longer offers an incremental cache or superseded objects from a profile with no Cargo lock file. Apply always refused them as `skip_locked`, and until then they counted towards a reclaim budget. They are preserved with that reason.
- A disruptive trigger (`interrupt_active_build`) no longer plans an incremental cache that has a write of its own inside the keep window. Apply refused it under the lock, so the run reclaimed nothing from it.
- Under `balanced`, `aggressive`, `sweep` and `custom`, a plan lists the superseded objects of a directory before the directory's other files. Apply works through a plan in order, and deleting the other files first made the group no longer match the plan, so it was skipped as stale.
- A target inside another target, such as the `target/llvm-cov-target` that `cargo llvm-cov` builds into, is planned once. The scan found it as a target and the outer target listed the same directory as a profile, so each path had two plan entries: both counted towards a reclaim budget, and apply deleted one and reported the other as stale.
- A cleanup no longer protects the same target's caches from the next run. Deleting superseded objects or a cache changed the time of the directory that held them, and creating a missing lock file changed the profile directory and added a new file; the recent-write check read each as a build and preserved the target's caches for a whole keep window. Apply now puts those directory times back while it holds the profile's Cargo locks, and gives a lock file it creates the profile's earlier time. Where a time cannot be restored the target stays protected for longer.
- Finite cache-maintenance guards explicitly release Cargo profile locks on success and validation failure, even when an inherited or duplicated descriptor remains open.

---

## [0.6.1] - 2026-11-06

### Changed

- `README`, crate description: state what the crate does.

---

## [0.6.0] - 2026-10-12

### Security

- Updated `crossbeam-epoch` to 0.9.20 for RUSTSEC-2026-0204 (invalid pointer dereference in the `fmt::Pointer` impl), reached transitively through `rayon`.
- Every third-party GitHub Action is pinned to a commit SHA instead of a mutable tag, and checkouts no longer persist the workflow token into `.git/config`.
- New `deny.toml` and CI audit job: `cargo deny --exclude-dev check` gates advisories, an allow-listed license set, and crates.io-only sources on every PR and release.

### Fixed

- Recheck build processes and target-wide recent writes before applying a saved build-artifact plan. Preserve candidates when their target became active after planning. This is an apply-time check, not a Cargo build lock.
- Reject symlink ancestors when validating and deleting saved build-artifact plans, so a replaced parent directory cannot redirect a previously planned deletion. This check does not make concurrent path resolution and deletion atomic.
- Require the conventional `target` directory name before accepting generic `CACHEDIR.TAG` evidence. Custom Cargo output directories remain supported through Cargo configuration or `.rustc_info.json`.

- The scheduler service never pruned its own state, so plans, reports, and run logs grew unbounded — on a large workspace a plan snapshot reaches hundreds of megabytes, so a 5-minute trigger wrote gigabytes per hour. The service now prunes at startup (clearing any existing backlog) and after every cycle; terminal `apply` prunes the reports directory it writes to.

### Changed

- Saved plans are compact and dictionary-encoded: values repeated across entries live once in `plan.dictionaries`, which entries index into. Background-service plans additionally summarize active-build skips as one `active_skips` record per target; `--save-plan` still writes every entry, and `totals` always counts them all. On a 78,928-entry plan: 59.0 MB → 19.7 MB, or 0.67 MB for a service plan.
- `PERSISTED_PLAN_SCHEMA_VERSION` is now 2; version-1 plans are rejected rather than migrated. Regenerate them.

### Added

- CI job enforcing the MSRV declared in `Cargo.toml` (`rust-version`), which nothing checked before.
- `persist_audit_plan` for writing a plan as a run record rather than an editable document.
- `[scheduler.retention]`: `keep_plans` (32), `max_plan_age` (14d), `max_plans_size` (1 GiB), `keep_reports` (32), `max_log_size` (64 MiB, rotates `runs.jsonl` and `scheduler.log`), `keep_rotated_logs` (2), `enabled`. Defaults apply without config changes; `0` disables a count budget, `enabled = false` disables retention. Pruning is newest-first and always keeps the most recent plan; a prune failure is reported by `scheduler service status` instead of stopping the run.

---

## [0.5.0] - 2026-07-22

### Added

- Background triggers are now an array — configure any number of independent `[[background.trigger]]` blocks, each with its own cadence, limiter, policy, and disruptiveness. A trigger with no limiter is periodic; one with a limiter fires only when breached. (Replaces the single `[background.periodic]` / `[background.trigger]` tables.)
- Per-trigger `whole_target` override (defaults to `[policy].whole_target`). Unattended `delete` still requires the `aggressive` policy and `allow_unattended_whole_target_delete = true`.
- Per-trigger disruptiveness toward active builds:
  - `interrupt_active_build = true` — delete in-use artifacts and whole targets even while a build runs (the build fails when its files vanish). Off by default; a normal trigger protects active builds entirely.
  - `kill_active_builds = true` — before cleaning, terminate the `cargo`/`rustc` processes building targets under the config `roots` (SIGTERM, a 5-second grace, then SIGKILL), so the disk fill stops and there is no active build left to protect. Only build processes inside `roots` are ever signalled, and never cargo-reclaim itself. This makes an emergency `only_when_disk_free_below`/`whole_target = "delete"` trigger able to stop a runaway build and reset its target instead of letting the disk reach 100%.

### Changed

- The single-table `[background.periodic]` / `[background.trigger]` form (0.3–0.4) is replaced by the `[[background.trigger]]` array. The deprecated flat `mode`/`check_every` form still normalizes into one trigger.
- Config parsing is now strict: an unknown or misspelled key in any config table is rejected with an actionable error at load time instead of being silently ignored. A wrong key can no longer leave a trigger mis-limited or a setting quietly unset.

### Fixed

- A `[[background.trigger]]` limiter written as `only_when_disk_free_below` (the documented spelling, matching the flat `[background]` form and the README) was silently ignored, because the array parser only accepted a different key name. The limiter therefore read as empty, so a disk-gated `sweep`/emergency trigger fired on **every** cadence regardless of free space — killing builds and cargo-cleaning targets when the disk was nowhere near the threshold. The disk-free limiter key is now `only_when_disk_free_below` everywhere, and unknown keys fail loudly (see above), so this class of silent misconfiguration cannot recur.
- Active-build protection no longer depends solely on the point-in-time process scan, which could be sampled in a gap between `rustc` invocations (or miss a build driver such as `cargo-nextest` it does not recognize) and let `StaleDeps`/`StaleIncremental` artifacts be deleted mid-build — deleting a live `--all-features` feature-variant the running build still links, which cargo will not rebuild while its fingerprint DB considers it fresh, breaking the build. A build writes into its target continuously, so the target's newest artifact mtime is now used as a race-free signal: while any artifact in a target was written within `[planner].recent_write_keep_window`, the whole target is protected — including the stale classes, whose own mtimes are old by definition and were previously guarded by the process scan alone. Reclaim still happens between builds, and a disruptive `interrupt_active_build`/`kill_active_builds` trigger still opts out.

---

## [0.4.0] - 2026-07-22

### Added

- New `sweep` policy: cargo-sweep-style reclamation of cold final binaries (`final_executable`, `final_rlib`, `final_library`, `final_wasm`) once they are older than a sweep age threshold, on top of the balanced removable set. It never deletes whole targets, docs, packages, or unknown files, and — like every policy — reclaims nothing from a target with an active build. Configure the age gate with `[planner].sweep_older_than` (default 24h).
- Per-trigger policy override: a `[background.periodic]` or `[background.trigger]` block may set its own `policy` (e.g. `policy = "sweep"`), so a disk-pressure trigger can reclaim more aggressively than the routine cadence while still satisfying the unattended high-policy gate.

### Notes

- Active builds remain fully protected: while any `cargo`/`rustc` process is touching a target, cargo-reclaim reclaims nothing from it (it cannot distinguish a superseded hash variant from a live feature-variant the linker needs without cargo's fingerprint DB). Age-based reclaim happens between builds, where cargo re-plans and rebuilds anything removed.

---

## [0.3.0] - 2026-07-21

### Added

- Split the `[background]` watcher into independent, composable trigger blocks: `[background.periodic]` (fires on a timer) and `[background.trigger]` (fires on a poll). Configure either or both, so a routine cadence and a responsive disk-pressure gate can run at once — the latter can trim the instant free space crosses a threshold instead of waiting for the next periodic pass.
- Introduced the *limiter* concept, orthogonal to the trigger: each block may carry `only_when_disk_free_below`, `min_free_disk`, or `max_target_size`. With no limiter a fired run always cleans; with a limiter it cleans only when a threshold is breached. Disk limiters use a cheap free-space check; `max_target_size` scans target sizes.
- Surfaced non-fatal config deprecation notices through `ReclaimConfig::deprecations`, printed as warnings by the scheduler commands.

### Changed

- `mode` is no longer a `[background]` key; how a run is triggered is now expressed by the presence of the `periodic`/`trigger` blocks. Policy and budget config still govern what a run removes and how much.

### Deprecated

- The flat `[background]` keys `mode`, `check_every`, `only_when_disk_free_below`, and `min_free_disk` are still accepted and normalized into the new blocks (with a warning), and will be removed in 0.4. `mode = "periodic"` maps to a `[background.periodic]` block; `mode = "threshold"` maps to a `[background.trigger]` block that inherits `[policy].max_target_size` as a limiter.

### Fixed

- Kept the background inventory from aborting a run when a concurrent `cargo build` deletes an artifact (for example a `deps/*.rcgu.o` object file) between directory enumeration and the snapshot's stat; the vanished path is now skipped like the stale-deps and stale-incremental passes already did, instead of failing the run.

---

## [0.2.2] - 2026-07-07

### Fixed

- Rejected a `plan --json` dry-run report (or an unrecognized file) passed to `apply --plan`, `edit-plan --plan`, or `cargo-home apply --plan` with an actionable error that points at `--save-plan`, instead of a raw serialization error about a missing `id` field ([#1](https://github.com/ml-rust/cargo-reclaim/issues/1)).
- Discovered a shared `CARGO_TARGET_DIR` or `build.target-dir` that lives on a different filesystem than the project root without requiring `--cross-filesystems`; the flag now governs incidental traversal only, not explicitly configured output locations ([#2](https://github.com/ml-rust/cargo-reclaim/issues/2)).
- Recognized a cargo target directory by its `.rustc_info.json` marker regardless of directory name, so a shared target directory named e.g. `cargo-target` is listed and cleanable; the generic `CACHEDIR.TAG` marker still requires the conventional `target` name ([#2](https://github.com/ml-rust/cargo-reclaim/issues/2)).

### Changed

- Explained empty `list` results, distinguishing "no Rust project found under the scanned roots" from "Rust projects found, but no cleanable target directories," in both terminal and JSON output.

---

## [0.2.1] - 2026-07-05

### Fixed

- Summarized foreground cleanup/apply terminal output by default and wrote complete per-run JSON reports under the cargo-reclaim state directory.

---

## [0.2.0] - 2026-07-05

### Changed

- Made `cargo-reclaim <roots...>` the primary cleanup assistant entrypoint, with smart trim as the default cleanup mode for active projects.
- Made `cargo-reclaim list <roots...>` the read-only target inventory surface and removed the old public `targets` command surface.
- Moved explicit whole-target deletion to the cleanup assistant path with `--target <path> --delete-target --yes`, keeping whole-target cleanup separate from default smart trim.
- Updated CLI help, JSON inventory output, README examples, and release preparation metadata around the 0.2.0 command model.

### Added

- Real terminal assistant coverage for selector, mode, confirmation, cancellation, page-skipping flags, and non-TTY guard behavior.
- Deterministic CLI integration test isolation from live cargo/rustc process scans.

### Fixed

- Improved target inventory sizing throughput and stale plan-test stability before the 0.2.0 release.

---

## [0.1.1] - 2026-07-04

### Fixed

- Support Cargo subcommand invocation through `cargo reclaim ...` by accepting Cargo's leading `reclaim` shim argument before normal command parsing.

---

## [0.1.0] - 2026-07-03

> First release of cargo-reclaim: safe Cargo artifact cleanup for real Rust workstations.

### Added

#### Planning and apply

- Read-only scan and plan workflows for Cargo target directories.
- Persisted cleanup plans with expiration and apply-time revalidation.
- Policy modes: `observe`, `conservative`, `balanced`, `aggressive`, and `custom`.
- Ignore, skip, recent-write, keep-size, and rustc/toolchain preservation controls.

#### Target cleanup

- Cargo target discovery from project roots, Cargo configuration, and target-root evidence.
- Interactive target directory discovery and selected whole-target cleanup through `cargo-reclaim targets` and `cargo-reclaim targets clean`.
- Partial cleanup classes for incremental artifacts, fingerprints, build-script caches, dep-info files, temporary files, object metadata, stale fingerprint-group intermediates, stale hashed `deps` variants, old deps outputs guarded by recent-write windows, and stale incremental sessions or unit variants.
- Protected classes for whole targets, docs, packages, timings, final binaries, final libraries, final `.rlib`, final `.wasm`, and unknown artifacts.

#### Cargo home

- Cargo home cache reporting.
- Cargo home cleanup plans and saved-plan apply.

#### Scheduler

- Config-driven scheduler execution.
- Resident scheduler service support with platform preview/install/uninstall flows for Linux `systemd-user`, macOS `launchd`, and Windows Task Scheduler.
- Active `cargo`/`rustc` process detection on Linux through procfs and on macOS/Windows through a native process-table provider.
- Threshold background cleanup with per-target size ceilings, target size goals, absolute free-space triggers, and durable service state.
- Durable scheduler run logs and state directories.

#### Cargo config

- Read-only Cargo config recommendations.
- Cargo config preview and explicit apply flow.

#### Documentation and automation

- Saved plan editing with list, selector, and interactive modes.
- JSON output for automation-friendly scan, plan, scheduler, target, and Cargo home workflows.
- Deep directory measurement for CLI, scheduler, and background service planning, so cleanup budgets and reported sizes reflect real directory contents.
- Scheduler service status that keeps `running` when PID liveness cannot be inspected from the current environment instead of falsely reporting a stale service.

### Safety

- Destructive flows require explicit confirmation with `--yes`.
- Saved apply flows revalidate path kind, size, modification time, and symlink state before deletion.
- Whole-target deletion remains separate from partial artifact trimming and requires explicit selected target cleanup or whole-target policy configuration.

---

[0.2.2]: https://github.com/ml-rust/cargo-reclaim/releases/tag/v0.2.2
[0.2.1]: https://github.com/ml-rust/cargo-reclaim/releases/tag/v0.2.1
[0.2.0]: https://github.com/ml-rust/cargo-reclaim/releases/tag/v0.2.0
[0.1.1]: https://github.com/ml-rust/cargo-reclaim/releases/tag/v0.1.1
[0.1.0]: https://github.com/ml-rust/cargo-reclaim/releases/tag/v0.1.0
