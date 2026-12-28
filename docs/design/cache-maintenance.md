# Coordinated cache maintenance

The hourly workstation cleaner must reclaim build caches without racing Cargo,
deleting runnable outputs, or requiring agents to use a wrapper. It must also
keep working in a project that is built all day, because that is where the
space goes.

## The Cargo profile lock

Apply acquires the profile's native Cargo locks with the same advisory OS
locking primitive as Cargo before it deletes an incremental cache or a group of
superseded objects. Acquisition is nonblocking: busy, uninspectable and
unsupported scopes are reported as `skip_locked`. The guard spans revalidation
and deletion, and never removes or replaces a lock file or its parent. It
explicitly unlocks when the operation finishes, including post-acquisition
validation failures, rather than allowing an inherited or duplicated descriptor
to prolong the maintenance lease. This finite lease is separate from the
scheduler's process-lifetime singleton lock. Planning and validation remain
read-only. Unix verifies lock inode identity; Windows denies delete sharing
while holding the lock handle.

Which file excludes a build depends on the Cargo version and layout:

| Cargo | Layout | Held for the whole build, in the profile with the objects and caches |
| --- | --- | --- |
| 1.95 | any | `.cargo-lock`, exclusive |
| 1.97 and later | default | `.cargo-lock`, shared, and `.cargo-build-lock`, exclusive |
| 1.97 and later | separate `build.build-dir` | `.cargo-build-lock`, exclusive, and no `.cargo-lock` at all |

Cargo 1.97 and later also hold `.cargo-artifact-lock` beside the final
artifacts. cargo-reclaim does not take it: with a separate build directory it is
not in the profile that holds the caches. The table was observed with Cargo
1.95.0, 1.97.0, 1.99.1 and 1.100.1 by `tests/real_cargo_locks.rs`, which prints
the lock files a held build leaves and how each is held.

cargo-reclaim therefore takes both `.cargo-build-lock` and `.cargo-lock`,
exclusively, and applies the regular-file, symlink and identity checks to each.
When only one exists it creates the other. Locking only the files that exist is
not enough: a `.cargo-lock` left in a build directory by an older Cargo would be
free while a newer Cargo builds there under `.cargo-build-lock`. A profile with
neither file is reported as `skip_locked` and nothing is created, because
nothing shows that Cargo locks that directory. If the second lock cannot be
taken, the first is released.

The locks are held for one entry at a time: one cache, or the superseded objects
of one directory. A Cargo build that starts meanwhile waits on its own lock for
that long and then proceeds; it gets in between two entries. Deleting 20,224
superseded objects from one directory held the locks for 2.4 to 6.2 seconds on a
busy Mac. The hold also grows with the size of the crate's linked outputs, which
are read again under the lock to find the sets they name. There is no cap on the
hold.

The profile is resolved from the entry's path: the parent of an `incremental`
ancestor that holds either lock file for a cache, and the parent of `deps/`,
`examples/` or `build/<package>/<unit hash>/out/` for an object directory.
Profile names and marker files are not used to pick a lock directory.

Checks that need no lock run first. A path with a symlinked ancestor, or a
target that became active after planning, is reported as `skip_stale_plan`
without creating a lock file. Symlink-ancestor rejection is one rule for plan
revalidation and lock acquisition; it accepts only the macOS system aliases
`/var` and `/tmp` while they resolve into `/private`.

Other artifact classes retain their existing safety model. The lock is not
permission to delete an entire target or compiled outputs.

### Directory times

Removing a file updates the time of the directory that held it, and creating a
lock file updates the profile directory and is itself a new file. The
recent-write check reads all of these as a build, so each cleanup would protect
the target's caches from the next one for a whole keep window: an object
cleanup in a target last built 47 hours ago kept its cache for 48 more.

The walk must keep reading directory times. A session that reuses a unit hard
links the existing object, which keeps its old time, so the directory can be the
only sign of a real build. Apply instead undoes its own change:

- Under both locks it reads the time of the directory it is about to change:
  the object directory for superseded objects, the parent of the cache for a
  cache. After deleting, it sets that time again. Cargo cannot write the profile
  between the read and the restore.
- Before it creates a missing lock file it reads the profile directory's time.
  Once both locks are held and verified, it restores that time and gives the
  file it created the same time. A file is known to be created here because it
  is opened with create-new.

Nothing is restored when the time could not be read, when nothing was deleted,
or when the locks were not obtained: a busy profile whose second lock file was
just created keeps its new time. Classes that are deleted without the lock
leave directory times as they fall. A restore that fails is ignored, and
Windows cannot open a directory to set its time; in both cases the target stays
protected for longer, never less.

Restoring can hide a change only where Cargo is not excluded:

- A tool that writes the object directory without Cargo's lock during the hold.
  A new file there carries its own time and is still seen; a hard link, rename
  or removal by such a tool would be hidden.
- A change to the profile directory's own entries between reading its time and
  taking the locks, when a lock file is created. That is two system calls
  apart, happens once per profile, and a Cargo build that finishes in between
  still leaves files with new times.

## Incremental caches

The conservative planner measures each `incremental` directory as one aggregate
candidate, avoiding dependency fingerprint and per-file classification passes.
One walker finds the profile directories for caches and superseded objects
alike.

When a keep window is set, the planner asks the same question apply asks: was
anything in the target written inside the window? One function answers it for
both, under every policy and for a whole target. It reads metadata only, stops
at the first recent write, does not enter configured skips, and protects a
write whose age equals the window. A path that vanishes or cannot be read
during the walk cannot show the target is idle, so its entries are preserved
with the error as their reason and the plan still completes. Without this a
plan offered caches of a target with a recent dependency write, apply refused
them, and a budgeted run that chose them freed nothing. The target is not
walked without a keep window, under a disruptive trigger, which waives the
check at apply too, or when a candidate's own time already shows a recent
write.

The planner also preserves a cache or an object group whose profile has no
Cargo lock file, because apply never deletes there. The check reads the
directory and creates nothing.

Candidate age is the newest descendant write, not the cache directory's own
mtime. It belongs to the candidate, not to the target, so a disruptive trigger
does not waive it: apply rechecks it under the lock whatever the trigger. Configured skips use the inventory's lexical path normalization; a
skipped descendant protects its aggregate cache even when an equivalent path
contains `..`. Saved incremental directory plans carry a metadata-only
fingerprint of descendant names, kinds, lengths and mtimes. Apply revalidates it
under the lock without hashing cache file contents, and rechecks descendant age
there even when a disruptive trigger waived target-wide protection. Legacy saved
incremental-directory plans without a fingerprint require regeneration.

One target that cannot be read does not stop the others. A read error while
inventorying a target is recorded as a `read_error` skipped path and planning
continues. Only the cache directory itself must be a real directory: a symlink
inside a cache is measured as the link, by planning, by the saved fingerprint
and by the deleted-bytes count alike, and deletion removes the link without
following it. A path that vanishes between planning and saving is saved without
a fingerprint, and apply refuses an entry of these classes whose fingerprint is
missing, so it can never be deleted even if the path reappears.

Deleting a cache costs a full recompile of the crate, so caches keep every
activity protection: an observed Cargo or rustc process, or a write inside the
keep window anywhere in the target, preserves them.

## Superseded object sets

With incremental compilation each rustc session writes the crate's complete
object set as `<crate>-<hash>.<unit>.<session>.rcgu.o` (a binary in the unit
layout uses its bare target name) and leaves earlier sessions' sets behind.
Nothing removes them. In one measured worktree they were 35.8 GiB of a 41 GB
target. Non-incremental objects (`<crate>-<hash>.<crate>.<hash>-cgu.<n>.rcgu.o`)
are overwritten in place and never match the pattern.

### Which set is current

A session hard-links the units it reuses, so a set's files carry the time each
unit was last compiled, not the time the set was written. "Newest mtime wins" is
therefore wrong: a session that reuses every unit and drops the most recently
compiled one produces a current set whose newest mtime is older than a
superseded set's. Sets from sessions that recompiled nothing share every inode
and tie exactly.

A set is kept when any of these holds:

1. It contains the most recently compiled object of the crate. That object was
   written by the latest session that compiled anything. Ties keep every tied set.
2. A linked output of the same crate in the same directory names the set. An
   rlib or static library names its members, and a Mach-O binary's debug map
   names each object file, in both cases by file name. The output is scanned for
   `.<session>.rcgu.o`; no object format is parsed.
3. Every object in it is a hard link to an object already kept. Such a set costs
   no disk space, and its age relative to the kept sets cannot be established.
   This is the rule that covers the dropped-unit case.

Rule 2 is independent of timestamps, so a clock that stepped backwards cannot
cause the set a binary was linked from to be removed. If a linked output cannot
be read or is a symlink, or any object of the crate is not a regular file,
nothing is reported for that crate. A symlink is not followed, so what it names
is unknown. A directory with a linked output's name, such as a `.dSYM` bundle,
is not a linked output and is ignored.

Nothing is reported either for a crate with no linked output beside its
objects. A link that fails removes `deps/<crate>-<hash>` after the session has
written its set, and leaves the hard link Cargo made of the earlier program at
`<profile>/<name>`. That program still names the earlier set, which rule 1 no
longer covers and which nothing in `deps/` names. The next link that succeeds
puts an output back and releases the sets. A linked output is the crate's stem,
with or without a `lib` prefix, alone or with one extension; dep-info (`.d`),
metadata (`.rmeta`), a lone object (`.o`) and a debug package (`.dwp`) are not,
because they can be present without a link having succeeded. On the measured
projects this rule held back 0 bytes of 80.6 GiB of superseded sets.

### Why the activity protections do not apply

The planner's process check and target-wide recent-write window, and the
apply-time recheck of both, exist because cargo-reclaim cannot tell which
artifacts a running build needs. They would preserve superseded sets for as long
as a project is being worked on: each build refreshes the target's newest mtime
and adds another set. This class is exempt from them, and only this class, on
three grounds:

- No later compile, link or fingerprint check reads an earlier session's set.
  rustc links only the set it just wrote, and Cargo does not track these files.
- The keep rule preserves everything a debugger or a panic backtrace can still
  resolve for a binary left where Cargo linked it. A binary's debug map points at its own crate's
  loose objects, which are kept because the binary beside them names them, and
  at members of library rlibs, never at a library's loose objects. An older
  binary that was not relinked after a library changed has already lost that
  library's debug information, because the rlib was overwritten; removing the
  library's loose sets changes nothing for it.
- Apply holds the profile's Cargo locks while it re-runs the same rule and
  removes the files, so no Cargo build can add or link a set in between.

A copy of an older build kept somewhere else is not protected. On macOS its
debug map names objects in the target directory, and once a later build replaces
the binary there, nothing in that directory names the copy's set. The set is
then superseded, and deleting it takes the copy's debug information for its own
crate. A `.dSYM` bundle made with `dsymutil` before copying carries the debug
information with the binary.

Deleting superseded sets was observed on macOS to leave the build fresh and the
next rebuild normal, in both layouts, and to add no `dsymutil` warnings for a
binary left in place.

### Plans and apply

A plan carries one entry per object directory. Its path is the directory, which
is never deleted, its size is what deletion releases, and its fingerprint covers
the name, length, mtime and inode of every superseded file. Apply recomputes the
group under the lock and deletes only when the fingerprint matches, so it removes
exactly the planned files and only while they are still superseded. A build
between plan and apply changes the group and makes the entry stale. The
fingerprint has its own prefix, so it can never match a whole-path fingerprint
of the directory.

In a per-file inventory (`balanced` and broader) the group replaces the file
candidates it covers, so no file is planned twice. The groups come first in the
plan. Apply works through a plan in order, and those policies also plan the
current set's objects: removing them first would leave one set, nothing would
be superseded, and the group would be skipped as stale.

### Reclaim budgets

A budget stops a plan once it reaches its goal, so that a run forces no more
rebuilding than the goal needs. Deleting a superseded set forces none, so a
budget never preserves one: a run short of its free-disk goal by 14 GiB would
otherwise leave most of the superseded sets in place, hour after hour, and could
pass over the target that exceeded its size limit. Their bytes count towards the
budget first, and classes that do cost a rebuild are taken only for the
remainder. No other class is exempt.

### Limits

- Unix only. Other platforms expose no stable file identity or link count, so
  nothing is reported there.
- Sets kept under rule 3 use no disk space but their directory entries
  accumulate, one set per relink.
- Tools that invoke rustc without Cargo do not take the lock. Their new sets are
  never in a plan, and the fingerprint rejects a group that changed.

## Sizes

rustc hard-links each object between the incremental cache and the output
directory. Sizes count a file once per measurement, so a target's size is the
disk it uses; summing file lengths roughly doubled it. A directory candidate
and every `deleted_bytes` figure exclude files that keep a link outside the
deleted paths, because deleting does not release them. Two candidates that each
hold one link of the same file both exclude it, so a plan's total is a lower
bound and the bytes reported at apply are exact for each deletion in turn. A
single-file entry still records the file's length, which apply compares to
detect a changed file. Non-Unix platforms count every directory entry.

## Cargo's unit layout

Cargo 1.100 was observed placing each build unit in
`<profile>/build/<package>/<unit hash>/` with `out/`, `fingerprint/` and `run/`
beneath, with no `deps/` or `.fingerprint/`. The path classifier labels
`build/<package>` as build-script output, which is right only for the old
`build/<package>-<hash>/` buckets. Inventory inspects the directory and reports
unit-layout directories as `build_units`, which no policy deletes; apply repeats
the inspection for saved `build_scripts` entries. Whole-target deletion and
superseded-object cleanup inside `out/` are unaffected. Detection is adapted
from Li0k's fork (commit `dfa63a7`).

## Pressure retention

An hourly trigger can select a shorter recent-write window from explicit
`[[background.retention]]` disk-pressure tiers. The smallest breached threshold
wins, independent of declaration order, without extra cleanup cycles. Normal
retention is unchanged when no tier is breached. Pressure changes retention,
never active-lock protection or the artifact classes allowed by the policy.

The workstation deployment uses the conservative policy, excludes the primary
Subcortex target and VM bases, retains the normal 48-hour window, and shortens
it to 4 hours below 40 GiB and 45 minutes below 20 GiB. It does not terminate
builds or automatically reclaim executables, test binaries or dependency outputs.

## Verification

`tests/real_cargo_locks.rs` is the cross-process test. It holds a real Cargo
build open in the middle, in the default layout and with a separate build
directory, and checks that apply reports `skip_locked` and removes nothing, that
the build then succeeds, and that the same cleanup goes ahead once Cargo has
finished. It runs the toolchain that runs the tests; set
`CARGO_RECLAIM_TEST_TOOLCHAIN` to a toolchain directory to run it against
another Cargo. It needs Unix and no network.

The other lock tests contend within the test process, through a second handle
on the lock file. They cover each lock file held alone, a shared holder, a
profile with no lock file, lock-file and ancestor symlink substitution, a
replaced lock file, and duplicate-descriptor lock release.

Tests also cover stale-plan changes, profile/target isolation, read-only
validation, normalized descendant skips, conservative output preservation,
retention-tier selection and validation, both layouts, the dropped-unit mtime
hazard, clock regression with a referenced set, references cut by a read
boundary, unreadable, symlinked and missing linked outputs, hard-link counting for target
sizes, candidates and deleted bytes, unit-layout preservation at plan and apply,
a target that cannot be read beside one that can, and a second run over a target
the first run cleaned.
