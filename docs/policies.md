# Policies and active build protection

A policy sets which artifact classes a plan can delete.
Set it with `--policy <kind>` or the `mode` key in `[policy]`.

## Policy kinds

| Policy         | Default | Automatic deletes in a plan                                                                 | Typical use                                              |
| -------------- | ------- | ------------------------------------------------------------------------------------------- | -------------------------------------------------------- |
| `observe`      | No      | Nothing. Cleanup-capable entries are preserved for reporting.                               | Inventory, dashboards, CI reporting, first run on a new machine. |
| `conservative` | No      | `incremental` and `superseded_objects` artifacts only.                                      | Active projects where rebuild impact must stay minimal.  |
| `balanced`     | Yes     | The default removable classes. See below.                                                   | Normal workstation cleanup and scheduled partial trimming. |
| `aggressive`   | No      | The same classes as `balanced`. Whole-target deletion stays separate.                       | One-off deep cleanup when rebuild cost is acceptable.    |
| `sweep`        | No      | The `balanced` classes plus cold final binaries. Final binaries need `[planner].sweep_older_than` age (default `24h`). | Disk-pressure recovery. Frees stale binaries and keeps the hot build path. |
| `custom`       | No      | The same classes as `balanced`.                                                             | Reserved for future config-driven tuning.                |

### Default removable classes

The `balanced`, `aggressive`, and `custom` policies delete these classes:

- `incremental`
- `build_scripts`
- `fingerprint`
- `fingerprint_group_intermediate`
- `stale_deps`
- `stale_incremental`
- `superseded_objects`
- `deps_output`
- `dep_info`
- `object_metadata`

`build_scripts` covers build-script output in the old layout, `build/<package>-<hash>/`.
`deps_output` entries delete only when `recent_write_keep_window` is set.
`sweep` adds `final_executable`, `final_library`, `final_rlib`, and `final_wasm` after the age gate.

## Protected outputs

These outputs stay protected under every policy except whole-target deletion:

- Whole target directories
- `docs`
- `package`
- `timings`
- `tmp`
- `final_executable`
- `final_library`
- `final_rlib`
- `final_wasm`
- `build_units`
- `unknown`

`sweep` releases the four `final_*` classes once they pass the age gate.

`tmp` is a `tmp` or `sqlx-tmp` directory in the target or a profile. Tests and tools own what is in it.
Cargo creates `target/tmp` when it compiles an integration test or benchmark, and not when it runs one that is already built.
If the directory is deleted in between, a test that writes to `CARGO_TARGET_TMPDIR` fails until it is recompiled.
Neither Cargo nor the operating system empties it, so remove old files there yourself and leave the directory in place.
This is separate from the system `/tmp`.

`build_units` is a `build/<package>` directory in Cargo's unit layout, where each build unit lives in `build/<package>/<unit hash>/`.
That directory holds the package's compiled outputs, not only build-script output, so no policy deletes it.
In this layout the `stale_deps`, `deps_output`, and `fingerprint` classes find nothing, because the files they describe sit inside build units.
The `final_*` outputs at the profile root are copies of files inside build units. `sweep` can remove those copies, not the originals.
Whole-target deletion still removes everything.
A target with only name-based evidence requires confirmation. Pass `--allow-name-only-targets` to include such targets as confirmation-only. The planner does not delete it automatically.

## Superseded object sets

With incremental compilation, every compile of a workspace crate writes a full set of object files named `<crate>-<hash>.<unit>.<session>.rcgu.o`.
Earlier sets stay in place. Cargo and rustc never read them again.
`superseded_objects` removes those earlier sets from `deps/` and `examples/` in the old layout and from each unit's `out/` directory in the unit layout.
Objects of non-incremental builds, such as registry dependencies, have a different name and are never matched.

A plan has one `superseded_objects` entry per directory. The entry's path is the directory. The directory itself is never deleted.

A reclaim budget (`target_size_goal`, `target_free_disk`) never preserves a `superseded_objects` entry.
The bytes still count towards the budget, so other classes are deleted only for the remainder.

cargo-reclaim keeps a set when any of these is true:

- The set holds the most recently compiled object of the crate. Sets that tie are all kept.
- A linked output of the same crate in the same directory names the set. An `.rlib` names its members, and a binary names the objects its debug information lives in.
- Every object in the set is a hard link to an object that is kept. Keeping such a set uses no disk space.

A crate with no linked output beside its objects has nothing superseded. A link that fails removes the output from that directory after the compile has written a new set, while the earlier program, for example `target/debug/<name>`, still names the earlier set. The sets are released by the next link that succeeds.

Modification times alone do not identify the current set. A compile that reuses every unit links the existing objects, so the newest set can have older timestamps than a superseded one. The third rule covers that case.

Deleting these sets does not make Cargo rebuild anything.
A binary left where Cargo linked it keeps its debug information, which a debugger and a panic backtrace both read for file and line. It refers to its own crate's objects, which are kept, and to members of library `.rlib` files, never to a library's loose objects.
A copy of an older build that you keep elsewhere can lose its debug information on macOS, where the debug information stays in the object files. After a later build replaces the binary in the target directory, nothing there names the copy's objects, and they become superseded.
Run `dsymutil` on a binary before you copy it out if you need to debug the copy later.

This class needs file identity and link counts, so it reports nothing on non-Unix platforms.
Sets that cost no disk space are left in place, so their directory entries accumulate.

## Active build protection

cargo-reclaim protects a whole target when a build is active on it. A target counts as active when either signal fires:

- A running `cargo` or `rustc` process has its working directory under the project root.
- A running `cargo` or `rustc` process references a path that overlaps the project root.
- A file in the target was written within the `--keep-recent-writes` window. The window must be set for this signal.

The planner reclaims nothing from an active target, with one exception described below. It cannot tell which artifacts a running build needs.
A superseded hashed `deps` variant can still be a live feature variant under `--all-features`.
Cargo also does not rebuild an output its fingerprint database considers fresh.

Reclaim happens between builds. Cargo re-plans and rebuilds anything it still needs on the next build.
A target under continuous heavy building cannot shrink through normal cleanup.
Use a disruptive trigger from [Scheduler](scheduler.md#disruptive-triggers), or run `cargo clean` in a quiet window.

### Cargo's profile lock

Cargo locks a profile for the whole of a build that writes it. Which file it locks depends on the version:

- Cargo 1.95 holds `<profile>/.cargo-lock` exclusively.
- Cargo 1.97 and later hold `.cargo-lock` shared and `.cargo-build-lock` exclusively.
- With a separate `build.build-dir`, Cargo 1.97 and later leave only `.cargo-build-lock` in the profile that holds the objects and caches.

Apply takes both files exclusively, without waiting, before it deletes an `incremental`, `stale_incremental`, or `superseded_objects` entry.
If only one of them exists, apply creates the other, so a leftover `.cargo-lock` from an older Cargo cannot hide a newer Cargo's build.
It revalidates and deletes while it holds both, then releases them. A build that starts meanwhile waits for that moment.
A profile whose lock is busy or cannot be verified is reported as `skip_locked`.
So is a profile with neither file: nothing shows that Cargo locks it, so apply deletes nothing there and creates no lock file.
Planning checks for the lock file too, without creating one, and preserves those entries with the reason `no Cargo lock file in the profile`.

Deleting under the lock, and creating a lock file, both change the modification time of a directory, which the recent-write signal reads as a build.
While apply holds both locks it puts those directory times back, and gives a lock file it created the time the profile had before. A cleanup therefore does not protect the same target's caches from the next run.
If a time cannot be put back, as on Windows, the target only stays protected for longer.
Planning and validation never create or take a lock.

`superseded_objects` is exempt from the two activity signals above.
Those signals would preserve the sets for as long as a project is being worked on, which is when they pile up.
The exemption is safe because the lock excludes Cargo while the files are re-derived and removed, the sets Cargo, a debugger or a panic backtrace can still use are kept, and no later build step reads the removed ones.
Every other class keeps the full protection. Incremental caches need both an inactive target and the lock.

Tools that run `rustc` directly, without Cargo, do not take this lock.

### Process detection

On Linux, cargo-reclaim reads `/proc` to find running processes.
On macOS and Windows, it uses the `sysinfo` crate.
Set `CARGO_RECLAIM_DISABLE_ACTIVE_PROCESS_DETECTION=1` to turn off process detection. The write-window signal still applies.

A disruptive trigger that sets `interrupt_active_build = true` skips active build protection on purpose.
It does not skip the profile lock, or the check that an incremental cache has no descendant written inside the keep window.
