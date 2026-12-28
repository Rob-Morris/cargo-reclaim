//! Object files left behind by earlier incremental compilations of a crate.
//!
//! With incremental compilation enabled, each rustc session writes the crate's
//! complete object set as `<crate>-<hash>.<unit>.<session>.rcgu.o` and leaves
//! the sets of earlier sessions in place. Units a session reuses are hard links
//! to the same inode as before, so their mtimes say when the unit was last
//! compiled, not when the set was written.
//!
//! Nothing Cargo or rustc does later reads an earlier set: a session links only
//! the set it wrote, and fingerprints do not track these files. The consumers
//! are a debugger and a panic backtrace, which follow the paths recorded in a
//! linked binary to find file and line. A set is therefore kept when any of
//! these hold, and is superseded otherwise:
//!
//! - it holds the most recently compiled object, so it belongs to the latest
//!   session that compiled anything (or ties with it);
//! - a linked output of the same crate beside it names the set;
//! - every object in it is a hard link to an object that is being kept, so
//!   keeping it costs nothing and its age relative to the kept sets is unknown.
//!
//! The last rule covers a later session that reused every unit and dropped the
//! newest one: its newest mtime is older than a superseded set's.
//!
//! A crate with no linked output beside its objects has nothing superseded. A
//! link that fails removes the output after the session wrote its set, while a
//! copy of the earlier binary, such as `target/debug/<name>`, still names the
//! earlier one. The next link that succeeds puts an output back.

/// Distinguishes this group fingerprint from the per-path fingerprints of other
/// artifact classes, which describe a path that is deleted whole.
#[cfg_attr(not(unix), allow(dead_code))]
pub(crate) const FINGERPRINT_PREFIX: &str = "superseded-objects-";

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(crate) struct SupersededObjects {
    /// Names of the superseded files directly inside the inspected directory.
    pub file_names: Vec<String>,
    /// Bytes released by deleting `file_names`. An object counts only when
    /// every one of its hard links is among them.
    pub reclaimable_bytes: u64,
    /// Identifies exactly this set of files, so apply deletes what was planned.
    pub fingerprint: String,
}

/// Proving a set is superseded needs inode identity and link counts, which the
/// standard library exposes only on Unix. Elsewhere nothing is reported.
#[cfg(not(unix))]
pub(crate) fn inspect(_directory: &std::path::Path) -> std::io::Result<SupersededObjects> {
    Ok(SupersededObjects::default())
}

#[cfg(unix)]
pub(crate) use unix::inspect;

/// `<stem>.<unit>.<session>.rcgu.o`. The stem is `<crate>-<hash>`, or the bare
/// target name for a binary in Cargo's unit layout. Objects of a non-incremental
/// build (`<stem>.<crate>.<hash>-cgu.<n>.rcgu.o`) are overwritten in place and
/// must not match: they have one more part, and their unit carries a `-cgu`.
#[cfg_attr(not(unix), allow(dead_code))]
fn parse_object_name(name: &str) -> Option<(&str, &str)> {
    let rest = name.strip_suffix(".rcgu.o")?;
    let (rest, session) = rest.rsplit_once('.')?;
    let (stem, unit) = rest.rsplit_once('.')?;
    let is_base36 = |text: &str| {
        text.bytes()
            .all(|byte| matches!(byte, b'0'..=b'9' | b'a'..=b'z'))
    };
    let valid = session.len() == 7
        && is_base36(session)
        && unit.len() >= 16
        && is_base36(unit)
        && !stem.is_empty()
        && !stem.contains('.');
    valid.then_some((stem, session))
}

#[cfg(unix)]
mod unix {
    use std::collections::{BTreeMap, HashSet};
    use std::fs::{self, Metadata};
    use std::io::{self, Read};
    use std::os::unix::fs::MetadataExt;
    use std::path::Path;
    use std::time::SystemTime;

    use sha2::{Digest, Sha256};

    use crate::hash::format_sha256;
    use crate::link_tally::LinkTally;

    use super::{FINGERPRINT_PREFIX, SupersededObjects, parse_object_name};

    struct ObjectFile {
        name: String,
        modified: SystemTime,
        metadata: Metadata,
    }

    type Sets<T> = BTreeMap<String, Vec<T>>;

    pub(crate) fn inspect(directory: &Path) -> io::Result<SupersededObjects> {
        let mut sets_by_stem: BTreeMap<String, Sets<String>> = BTreeMap::new();
        let mut other_names = Vec::new();
        for entry in fs::read_dir(directory)? {
            let Ok(name) = entry?.file_name().into_string() else {
                continue;
            };
            match parse_object_name(&name) {
                Some((stem, session)) => sets_by_stem
                    .entry(stem.to_owned())
                    .or_default()
                    .entry(session.to_owned())
                    .or_default()
                    .push(name),
                None => other_names.push(name),
            }
        }

        let mut superseded = Vec::new();
        for (stem, sets) in sets_by_stem {
            if sets.len() < 2 {
                continue;
            }
            // A set that cannot be described completely is not provably superseded.
            let Some(sets) = describe_sets(directory, sets)? else {
                continue;
            };
            superseded.extend(superseded_files(directory, &stem, sets, &other_names));
        }
        Ok(summarise(superseded))
    }

    fn describe_sets(directory: &Path, sets: Sets<String>) -> io::Result<Option<Sets<ObjectFile>>> {
        let mut described = Sets::new();
        for (session, names) in sets {
            let mut files = Vec::with_capacity(names.len());
            for name in names {
                let metadata = match fs::symlink_metadata(directory.join(&name)) {
                    Ok(metadata) => metadata,
                    Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(None),
                    Err(error) => return Err(error),
                };
                if !metadata.file_type().is_file() {
                    return Ok(None);
                }
                files.push(ObjectFile {
                    name,
                    modified: metadata.modified()?,
                    metadata,
                });
            }
            described.insert(session, files);
        }
        Ok(Some(described))
    }

    fn superseded_files(
        directory: &Path,
        stem: &str,
        sets: Sets<ObjectFile>,
        other_names: &[String],
    ) -> Vec<ObjectFile> {
        let newest = sets.values().flatten().map(|file| file.modified).max();
        let mut kept_inodes = HashSet::new();
        let mut undecided = Sets::new();
        for (session, files) in sets {
            if files.iter().any(|file| Some(file.modified) == newest) {
                kept_inodes.extend(files.iter().map(|file| file.metadata.ino()));
            } else {
                undecided.insert(session, files);
            }
        }
        drop_sets_that_cost_nothing(&mut undecided, &kept_inodes);
        if undecided.is_empty() {
            return Vec::new();
        }

        let Ok(Some(referenced)) = referenced_sessions(directory, stem, other_names, &undecided)
        else {
            // An output that is missing or unreadable cannot show which sets
            // are still named.
            return Vec::new();
        };
        for session in referenced {
            if let Some(files) = undecided.remove(&session) {
                kept_inodes.extend(files.iter().map(|file| file.metadata.ino()));
            }
        }
        drop_sets_that_cost_nothing(&mut undecided, &kept_inodes);
        undecided.into_values().flatten().collect()
    }

    fn drop_sets_that_cost_nothing(sets: &mut Sets<ObjectFile>, kept_inodes: &HashSet<u64>) {
        sets.retain(|_, files| {
            !files
                .iter()
                .all(|file| kept_inodes.contains(&file.metadata.ino()))
        });
    }

    /// Sessions named by the linked outputs of `stem`, or `None` when it has no
    /// linked output here. An rlib or static library names its members and a
    /// binary's debug map names each object it was linked from, in both cases
    /// by file name, so no object format is parsed.
    fn referenced_sessions(
        directory: &Path,
        stem: &str,
        other_names: &[String],
        candidates: &Sets<ObjectFile>,
    ) -> io::Result<Option<HashSet<String>>> {
        let mut referenced = HashSet::new();
        let mut has_linked_output = false;
        for name in other_names {
            if !is_linked_output_of(stem, name) {
                continue;
            }
            let path = directory.join(name);
            let file_type = fs::symlink_metadata(&path)?.file_type();
            // A directory such as a `.dSYM` bundle is not a linked output.
            if file_type.is_dir() {
                continue;
            }
            // A link may stand for the linked output, and its target is not
            // read, so what it names is unknown. That is reported as an
            // unreadable output.
            if !file_type.is_file() {
                return Err(io::Error::other(format!(
                    "{} is not a regular file",
                    path.display()
                )));
            }
            has_linked_output = true;
            if referenced.len() < candidates.len() {
                find_object_references(&path, candidates, &mut referenced)?;
            }
        }
        Ok(has_linked_output.then_some(referenced))
    }

    /// An executable (`<stem>`, `<stem>.exe`, `<stem>.wasm`) or a library
    /// (`lib<stem>.rlib`, `.a`, `.so`, `.dylib`): the stem alone or with one
    /// extension. Dep-info, metadata, a lone object and a debug package are
    /// written beside them without a link having succeeded, and names with
    /// more parts are objects and diagnostics.
    fn is_linked_output_of(stem: &str, name: &str) -> bool {
        let Some(suffix) = name
            .strip_prefix(stem)
            .or_else(|| name.strip_prefix("lib")?.strip_prefix(stem))
        else {
            return false;
        };
        match suffix.strip_prefix('.') {
            None => suffix.is_empty(),
            Some(extension) => {
                !extension.contains('.') && !["d", "rmeta", "o", "dwp"].contains(&extension)
            }
        }
    }

    fn find_object_references(
        path: &Path,
        candidates: &Sets<ObjectFile>,
        referenced: &mut HashSet<String>,
    ) -> io::Result<()> {
        const SUFFIX: &[u8] = b".rcgu.o";
        const SESSION: usize = 7;
        // Enough of the previous chunk to complete a `.<session>.rcgu.o` that
        // straddles a chunk boundary.
        const CARRY: usize = 1 + SESSION + SUFFIX.len() - 1;

        let finder = memchr::memmem::Finder::new(SUFFIX);
        let mut file = fs::File::open(path)?;
        let mut buffer = vec![0_u8; 1 << 20];
        let mut filled = 0;
        loop {
            let read = file.read(&mut buffer[filled..])?;
            if read == 0 {
                return Ok(());
            }
            filled += read;
            for end in finder.find_iter(&buffer[..filled]) {
                let Some(start) = end.checked_sub(SESSION + 1) else {
                    continue;
                };
                if buffer[start] != b'.' {
                    continue;
                }
                if let Ok(session) = std::str::from_utf8(&buffer[start + 1..end])
                    && candidates.contains_key(session)
                {
                    referenced.insert(session.to_owned());
                }
            }
            if referenced.len() == candidates.len() {
                return Ok(());
            }
            let carried = filled.min(CARRY);
            buffer.copy_within(filled - carried..filled, 0);
            filled = carried;
        }
    }

    fn summarise(mut files: Vec<ObjectFile>) -> SupersededObjects {
        files.sort_by(|left, right| left.name.cmp(&right.name));
        // A file that keeps a link outside these files survives their deletion.
        let mut links = LinkTally::default();
        let mut counted_bytes = 0_u64;
        let mut hasher = Sha256::new();
        for file in &files {
            counted_bytes = counted_bytes.saturating_add(links.count(&file.metadata));
            hasher.update(file.name.as_bytes());
            hasher.update([0]);
            hasher.update(file.metadata.len().to_le_bytes());
            hasher.update(file.metadata.ino().to_le_bytes());
            if let Ok(age) = file.modified.duration_since(SystemTime::UNIX_EPOCH) {
                hasher.update(age.as_nanos().to_le_bytes());
            }
            hasher.update([0]);
        }
        SupersededObjects {
            reclaimable_bytes: counted_bytes.saturating_sub(links.surviving_bytes()),
            file_names: files.into_iter().map(|file| file.name).collect(),
            fingerprint: format!("{FINGERPRINT_PREFIX}{}", format_sha256(&hasher.finalize())),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_incremental_session_objects_are_recognised() {
        assert_eq!(
            parse_object_name(
                "saudade_core-6377f2768c056d3e.05f7wqr8ve387sbhs8fweuy8t.11dopur.rcgu.o"
            ),
            Some(("saudade_core-6377f2768c056d3e", "11dopur"))
        );
        // A binary's unit directory names its objects after the bare target.
        assert_eq!(
            parse_object_name("saudade.05f7wqr8ve387sbhs8fweuy8t.11dopur.rcgu.o"),
            Some(("saudade", "11dopur"))
        );
        for other in [
            // Non-incremental dependency objects are rewritten in place.
            "tokio-0123456789abcdef.tokio.4b2e2af2ff08d7dc-cgu.08.rcgu.o",
            "anyhow-95392486f802bdc1.anyhow.4b2e2af2ff08d7dc-cgu.0.rcgu.o",
            "build_script_build.build_script_build.4b2e2af2ff08d7dc-cgu.0.rcgu.o",
            "app-0123456789abcdef.05f7wqr8ve387sbhs8fweuy8t.11dopur.rcgu.dwo",
            "app-0123456789abcdef.05f7wqr8ve387sbhs8fweuy8t.11DOPUR.rcgu.o",
            "app-0123456789abcdef.11dopur.rcgu.o",
            "libapp-0123456789abcdef.rlib",
        ] {
            assert_eq!(parse_object_name(other), None, "{other}");
        }
    }
}

#[cfg(all(test, unix))]
mod unix_tests {
    use std::fs;
    use std::path::{Path, PathBuf};
    use std::time::{Duration, SystemTime};

    use super::*;

    const STEM: &str = "app-0123456789abcdef";
    const UNIT_A: &str = "05f7wqr8ve387sbhs8fweuy8t";
    const UNIT_B: &str = "0ahl607vmwrojtll2x0zqg6p3";
    const UNIT_C: &str = "0b6oduiiiw0pdwvlwzlngal3a";

    struct Fixture(PathBuf);

    impl Fixture {
        fn new(name: &str) -> Self {
            let unique = SystemTime::now()
                .duration_since(SystemTime::UNIX_EPOCH)
                .unwrap()
                .as_nanos();
            let path = std::env::temp_dir().join(format!(
                "reclaim_superseded_{name}_{}_{unique}",
                std::process::id()
            ));
            fs::create_dir_all(&path).unwrap();
            Self(path)
        }

        fn object(&self, unit: &str, session: &str) -> PathBuf {
            self.0.join(format!("{STEM}.{unit}.{session}.rcgu.o"))
        }

        /// A unit compiled by `session`, `age` seconds before the fixture epoch.
        fn compile(&self, unit: &str, session: &str, bytes: usize, compiled_at: u64) {
            let path = self.object(unit, session);
            fs::write(&path, vec![b'o'; bytes]).unwrap();
            fs::File::options()
                .write(true)
                .open(&path)
                .unwrap()
                .set_modified(SystemTime::UNIX_EPOCH + Duration::from_secs(compiled_at))
                .unwrap();
        }

        /// A unit `session` reused from `earlier`: a hard link, as rustc makes.
        fn reuse(&self, unit: &str, earlier: &str, session: &str) {
            fs::hard_link(self.object(unit, earlier), self.object(unit, session)).unwrap();
        }

        /// The crate's binary, linked from `session`: its debug map names that
        /// set, as a Mach-O binary's does.
        fn link(&self, session: &str) {
            let debug_map = format!(
                "\0OSO /target/debug/deps/{}\0",
                file_name(&self.object(UNIT_A, session))
            );
            fs::write(self.0.join(STEM), debug_map).unwrap();
        }

        fn superseded(&self) -> SupersededObjects {
            inspect(&self.0).unwrap()
        }
    }

    impl Drop for Fixture {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    fn names(fixture: &Fixture, objects: &[(&str, &str)]) -> Vec<String> {
        let mut names: Vec<String> = objects
            .iter()
            .map(|(unit, session)| file_name(&fixture.object(unit, session)))
            .collect();
        names.sort();
        names
    }

    fn file_name(path: &Path) -> String {
        path.file_name().unwrap().to_str().unwrap().to_owned()
    }

    #[test]
    fn a_crate_with_one_set_has_nothing_superseded() {
        let fixture = Fixture::new("single");
        fixture.compile(UNIT_A, "sess001", 10, 100);
        fixture.compile(UNIT_B, "sess001", 10, 100);
        assert!(fixture.superseded().file_names.is_empty());
    }

    #[test]
    fn an_earlier_set_is_superseded_and_only_its_unshared_objects_are_reclaimable() {
        let fixture = Fixture::new("earlier");
        fixture.compile(UNIT_A, "sess001", 10, 100);
        fixture.compile(UNIT_B, "sess001", 20, 100);
        fixture.reuse(UNIT_A, "sess001", "sess002");
        fixture.compile(UNIT_B, "sess002", 30, 200);
        fixture.link("sess002");

        let superseded = fixture.superseded();

        assert_eq!(
            superseded.file_names,
            names(&fixture, &[(UNIT_A, "sess001"), (UNIT_B, "sess001")])
        );
        // UNIT_A's inode survives through the current set's hard link.
        assert_eq!(superseded.reclaimable_bytes, 20);
    }

    #[test]
    fn an_object_still_linked_from_the_incremental_cache_is_not_reclaimable() {
        let fixture = Fixture::new("cache_link");
        fixture.compile(UNIT_A, "sess001", 20, 100);
        fixture.compile(UNIT_A, "sess002", 30, 200);
        fs::hard_link(fixture.object(UNIT_A, "sess001"), fixture.0.join("cache.o")).unwrap();
        fixture.link("sess002");

        let superseded = fixture.superseded();

        assert_eq!(
            superseded.file_names,
            names(&fixture, &[(UNIT_A, "sess001")])
        );
        assert_eq!(superseded.reclaimable_bytes, 0);
    }

    /// The mtime hazard: `sess003` is current, reused every unit and dropped
    /// the unit `sess002` compiled last, so its newest mtime (200) is older
    /// than the superseded-looking `sess002` (300).
    #[test]
    fn a_current_set_that_dropped_its_newest_unit_is_kept() {
        let fixture = Fixture::new("dropped_unit");
        fixture.compile(UNIT_A, "sess001", 10, 100);
        fixture.compile(UNIT_B, "sess001", 20, 100);
        fixture.reuse(UNIT_A, "sess001", "sess002");
        fixture.compile(UNIT_B, "sess002", 30, 200);
        fixture.compile(UNIT_C, "sess002", 40, 300);
        fixture.reuse(UNIT_A, "sess002", "sess003");
        fixture.reuse(UNIT_B, "sess002", "sess003");
        fixture.link("sess003");

        let superseded = fixture.superseded();

        assert_eq!(
            superseded.file_names,
            names(&fixture, &[(UNIT_A, "sess001"), (UNIT_B, "sess001")])
        );
        assert_eq!(superseded.reclaimable_bytes, 20);
    }

    #[test]
    fn a_set_named_by_the_linked_output_is_kept_whatever_its_mtime() {
        let fixture = Fixture::new("referenced");
        fixture.compile(UNIT_A, "sess001", 10, 100);
        fixture.compile(UNIT_A, "sess002", 10, 200);
        // The clock stepped back before the session the binary was linked from.
        fixture.compile(UNIT_A, "sess003", 10, 150);
        fixture.link("sess003");

        assert_eq!(
            fixture.superseded().file_names,
            names(&fixture, &[(UNIT_A, "sess001")])
        );
    }

    // A link that fails removes the crate's output from this directory after
    // the session has written its set. A copy of the earlier binary elsewhere,
    // such as `target/debug/app`, still names the earlier set, and nothing
    // here shows that.
    #[test]
    fn a_crate_with_no_linked_output_beside_its_objects_has_nothing_superseded() {
        let fixture = Fixture::new("failed_link");
        fixture.compile(UNIT_A, "sess001", 10, 100);
        fixture.compile(UNIT_A, "sess002", 10, 200);

        assert!(fixture.superseded().file_names.is_empty());

        fixture.link("sess002");
        assert_eq!(
            fixture.superseded().file_names,
            names(&fixture, &[(UNIT_A, "sess001")])
        );
    }

    #[test]
    fn files_that_are_not_linked_outputs_do_not_release_a_set() {
        let fixture = Fixture::new("not_linked_outputs");
        fixture.compile(UNIT_A, "sess001", 10, 100);
        fixture.compile(UNIT_A, "sess002", 10, 200);
        for name in [
            format!("{STEM}.d"),
            format!("lib{STEM}.rmeta"),
            format!("{STEM}.o"),
            format!("{STEM}.dwp"),
            format!("{STEM}.{UNIT_A}.sess002.rcgu.dwo"),
            format!("{STEM}.long-type-1234567890.txt"),
            format!("{STEM}extra"),
        ] {
            fs::write(fixture.0.join(name), b"not linked").unwrap();
        }
        fs::create_dir(fixture.0.join(format!("{STEM}.dSYM"))).unwrap();

        assert!(fixture.superseded().file_names.is_empty());
    }

    #[test]
    fn a_library_or_executable_with_an_extension_is_a_linked_output() {
        for output in [
            format!("lib{STEM}.rlib"),
            format!("lib{STEM}.dylib"),
            format!("lib{STEM}.so"),
            format!("lib{STEM}.a"),
            format!("{STEM}.wasm"),
            format!("{STEM}.exe"),
        ] {
            let fixture = Fixture::new("linked_outputs");
            fixture.compile(UNIT_A, "sess001", 10, 100);
            fixture.compile(UNIT_A, "sess002", 10, 200);
            fs::write(fixture.0.join(&output), b"names no set").unwrap();

            assert_eq!(
                fixture.superseded().file_names,
                names(&fixture, &[(UNIT_A, "sess001")]),
                "{output}"
            );
        }
    }

    /// Three sets where only the oldest-looking one is unreferenced, plus the
    /// debug map that names `sess002`. Without the map both older sets go.
    fn two_older_sets_one_named(fixture: &Fixture) -> String {
        fixture.compile(UNIT_A, "sess001", 10, 100);
        fixture.compile(UNIT_A, "sess002", 10, 150);
        fixture.compile(UNIT_A, "sess003", 10, 200);
        format!(
            "\0OSO /target/debug/deps/{}\0",
            file_name(&fixture.object(UNIT_A, "sess002"))
        )
    }

    #[test]
    fn an_unreadable_linked_output_keeps_every_set() {
        use std::os::unix::fs::PermissionsExt;
        let fixture = Fixture::new("unreadable_output");
        let debug_map = two_older_sets_one_named(&fixture);
        let output = fixture.0.join(STEM);
        fs::write(&output, debug_map).unwrap();
        assert_eq!(
            fixture.superseded().file_names,
            names(&fixture, &[(UNIT_A, "sess001")])
        );

        fs::set_permissions(&output, fs::Permissions::from_mode(0o000)).unwrap();
        if fs::File::open(&output).is_ok() {
            // Running as root: permissions do not make the file unreadable.
            return;
        }

        assert!(fixture.superseded().file_names.is_empty());
    }

    #[test]
    fn a_symlinked_linked_output_keeps_every_set() {
        let fixture = Fixture::new("symlinked_output");
        let debug_map = two_older_sets_one_named(&fixture);
        let moved = fixture.0.join("moved-binary");
        fs::write(&moved, debug_map).unwrap();
        std::os::unix::fs::symlink(&moved, fixture.0.join(STEM)).unwrap();

        assert!(fixture.superseded().file_names.is_empty());
    }

    #[test]
    fn a_directory_named_like_a_linked_output_is_ignored() {
        let fixture = Fixture::new("dsym");
        two_older_sets_one_named(&fixture);
        fixture.link("sess003");
        fs::create_dir(fixture.0.join(format!("{STEM}.dSYM"))).unwrap();

        assert_eq!(
            fixture.superseded().file_names,
            names(&fixture, &[(UNIT_A, "sess001"), (UNIT_A, "sess002")])
        );
    }

    #[test]
    fn a_unit_layout_binary_without_a_hash_is_handled_like_any_crate() {
        let fixture = Fixture::new("bare_binary");
        let object = |session: &str| format!("app.{UNIT_A}.{session}.rcgu.o");
        for (session, compiled_at) in [("sess001", 100), ("sess002", 200), ("sess003", 150)] {
            let path = fixture.0.join(object(session));
            fs::write(&path, b"object").unwrap();
            fs::File::options()
                .write(true)
                .open(&path)
                .unwrap()
                .set_modified(SystemTime::UNIX_EPOCH + Duration::from_secs(compiled_at))
                .unwrap();
        }
        // `app-<hash>` belongs to another crate target and names nothing here.
        fs::write(fixture.0.join("app"), format!("OSO {}", object("sess003"))).unwrap();
        fs::write(fixture.0.join(format!("{STEM}.d")), object("sess001")).unwrap();

        assert_eq!(fixture.superseded().file_names, [object("sess001")]);
    }

    // The name is cut by the 1 MiB read boundary at every possible offset,
    // including with only its last byte in the second read.
    #[test]
    fn a_reference_that_straddles_a_read_boundary_is_found() {
        let fixture = Fixture::new("straddle");
        fixture.compile(UNIT_A, "sess001", 10, 100);
        fixture.compile(UNIT_A, "sess002", 10, 200);
        let name = file_name(&fixture.object(UNIT_A, "sess001"));
        for bytes_after_boundary in 1..=".sess001.rcgu.o".len() {
            let reference_start = (1 << 20) - name.len() + bytes_after_boundary;
            let mut archive = vec![b' '; reference_start];
            archive.extend_from_slice(name.as_bytes());
            fs::write(fixture.0.join(format!("lib{STEM}.rlib")), archive).unwrap();

            assert!(
                fixture.superseded().file_names.is_empty(),
                "{bytes_after_boundary} bytes after the boundary"
            );
        }
    }

    // `sess001` is neither newest nor named, but every object in it is a link
    // to an object of `sess002`, which the binary names. Its age relative to
    // `sess002` is unknown and keeping it costs nothing.
    #[test]
    fn a_set_that_only_links_to_a_named_set_is_kept() {
        let fixture = Fixture::new("links_to_named");
        fixture.compile(UNIT_A, "sess001", 10, 100);
        fixture.reuse(UNIT_A, "sess001", "sess002");
        fixture.compile(UNIT_A, "sess003", 10, 300);
        fixture.link("sess003");
        assert_eq!(
            fixture.superseded().file_names,
            names(&fixture, &[(UNIT_A, "sess001"), (UNIT_A, "sess002")])
        );

        fixture.link("sess002");

        assert!(fixture.superseded().file_names.is_empty());
    }

    #[test]
    fn sets_tied_for_newest_are_all_kept() {
        let fixture = Fixture::new("tie");
        fixture.compile(UNIT_A, "sess001", 10, 100);
        fixture.compile(UNIT_A, "sess002", 10, 100);
        assert!(fixture.superseded().file_names.is_empty());
    }

    #[test]
    fn a_set_with_an_irregular_member_leaves_the_crate_untouched() {
        let fixture = Fixture::new("irregular");
        fixture.compile(UNIT_A, "sess001", 10, 100);
        fixture.compile(UNIT_A, "sess002", 10, 200);
        std::os::unix::fs::symlink(
            fixture.object(UNIT_A, "sess001"),
            fixture.object(UNIT_B, "sess001"),
        )
        .unwrap();
        assert!(fixture.superseded().file_names.is_empty());
    }

    #[test]
    fn other_files_and_other_crates_are_never_reported() {
        let fixture = Fixture::new("others");
        fixture.compile(UNIT_A, "sess001", 10, 100);
        fixture.compile(UNIT_A, "sess002", 10, 200);
        fixture.link("sess002");
        let bystanders = [
            "tokio-0123456789abcdef.tokio.4b2e2af2ff08d7dc-cgu.08.rcgu.o",
            "other-fedcba9876543210.05f7wqr8ve387sbhs8fweuy8t.sess001.rcgu.o",
            "libapp-0123456789abcdef.rmeta",
            "app-0123456789abcdef.d",
        ];
        for bystander in bystanders {
            fs::write(fixture.0.join(bystander), b"keep").unwrap();
        }

        assert_eq!(
            fixture.superseded().file_names,
            names(&fixture, &[(UNIT_A, "sess001")])
        );
    }

    #[test]
    fn the_fingerprint_follows_the_exact_files_reported() {
        let fixture = Fixture::new("fingerprint");
        fixture.compile(UNIT_A, "sess001", 10, 100);
        fixture.compile(UNIT_A, "sess002", 10, 200);
        fixture.link("sess002");
        let before = fixture.superseded();
        assert_eq!(before, fixture.superseded());
        assert!(before.fingerprint.starts_with(FINGERPRINT_PREFIX));

        fixture.compile(UNIT_A, "sess003", 10, 300);
        fixture.link("sess003");

        let after = fixture.superseded();
        assert_eq!(after.file_names.len(), 2);
        assert_ne!(before.fingerprint, after.fingerprint);
    }

    // Apply deletes only when the fingerprint matches the plan, so it must
    // change when a planned file is rewritten or replaced under the same name.
    #[test]
    fn the_fingerprint_changes_with_a_files_time_length_or_identity() {
        let fixture = Fixture::new("fingerprint_fields");
        fixture.compile(UNIT_A, "sess001", 10, 100);
        fixture.compile(UNIT_A, "sess002", 10, 200);
        fixture.link("sess002");
        let planned = fixture.superseded();
        let superseded = fixture.object(UNIT_A, "sess001");
        let still_the_same_file_names = |changed: &SupersededObjects| {
            assert_eq!(changed.file_names, planned.file_names);
        };

        fixture.compile(UNIT_A, "sess001", 10, 101);
        let retimed = fixture.superseded();
        still_the_same_file_names(&retimed);
        assert_ne!(retimed.fingerprint, planned.fingerprint, "time");

        fixture.compile(UNIT_A, "sess001", 11, 100);
        let resized = fixture.superseded();
        still_the_same_file_names(&resized);
        assert_ne!(resized.fingerprint, planned.fingerprint, "length");

        // A different file with the planned name, length and time. It is made
        // while the planned one exists, so it cannot reuse the inode number.
        fixture.compile(UNIT_A, "sess001", 10, 100);
        assert_eq!(fixture.superseded().fingerprint, planned.fingerprint);
        let replacement = fixture.0.join("replacement");
        fs::copy(&superseded, &replacement).unwrap();
        fs::File::options()
            .write(true)
            .open(&replacement)
            .unwrap()
            .set_modified(SystemTime::UNIX_EPOCH + Duration::from_secs(100))
            .unwrap();
        fs::rename(&replacement, &superseded).unwrap();
        let replaced = fixture.superseded();
        still_the_same_file_names(&replaced);
        assert_ne!(replaced.fingerprint, planned.fingerprint, "identity");
    }
}
