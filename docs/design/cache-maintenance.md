# Coordinated cache maintenance

The hourly workstation cleaner must reclaim idle worktree caches without racing
Cargo, deleting runnable outputs, or requiring agents to use a wrapper.

Incremental-cache apply acquires the profile's native `.cargo-lock` with the
same advisory OS locking primitive as Cargo. Acquisition is nonblocking: busy,
uninspectable and unsupported scopes are reported as `skip_locked`. The guard
spans snapshot revalidation and deletion, and never removes or replaces the
lock file or its parent. It explicitly unlocks when the operation finishes,
including post-acquisition validation failures, rather than allowing an inherited
or duplicated descriptor to prolong the maintenance lease. This finite lease is
separate from the scheduler's process-lifetime singleton lock. Planning and
validation remain read-only. Other
artifact classes retain their existing safety model; this is not permission to
delete an entire target or compiled outputs under a profile lock.

The conservative planner inventories only incremental directories and measures
their contents as aggregate candidates, avoiding dependency fingerprint and
per-file classification passes. Candidate age is the newest descendant write,
not the cache directory's own mtime. Configured skips use the inventory's
lexical path normalization; a skipped descendant protects its aggregate cache
even when an equivalent path contains `..`. Saved incremental directory plans carry a metadata-only fingerprint of descendant names, kinds, lengths and mtimes. Apply revalidates it under the lock without hashing cache file contents. Legacy saved incremental-directory plans without a fingerprint require regeneration. Unix verifies lock inode identity; Windows denies delete sharing while holding the lock handle.

An hourly trigger can select a shorter recent-write window from explicit
`[[background.retention]]` disk-pressure tiers. The smallest breached threshold
wins, independent of declaration order, without extra cleanup cycles. Normal
retention is unchanged when no tier is breached. Pressure changes retention,
never active-lock protection or the artifact classes allowed by the policy.

The workstation deployment uses the conservative policy, excludes the primary
Subcortex target and VM bases, retains the normal 48-hour window, and shortens
it to 4 hours below 40 GiB and 45 minutes below 20 GiB. It does not terminate
builds or automatically reclaim executables, test binaries or dependency outputs.

Verification includes cross-process native lock contention, stale-plan changes,
lock-file and ancestor symlink substitution, profile/target isolation, read-only
validation, duplicate-descriptor lock release, normalized descendant skips,
conservative output preservation, and retention-tier selection.
