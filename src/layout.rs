//! Finds the build artifacts below a target or build dir.
//!
//! The layout is a property of the files on disk, not of the installed cargo: a dir can hold
//! artifacts from before and after an upgrade to cargo 1.100, even within one profile.
//! See `src/compiler/layout.rs` in the cargo repository for both layouts.

use std::{
    ffi::OsStr,
    fs,
    io::ErrorKind,
    path::{Path, PathBuf},
};
use walkdir::WalkDir;

use crate::fingerprint::hash_from_path_name;

/// Artifacts that can be swept, by the build-dir layout they are stored in.
#[derive(Debug, PartialEq)]
pub enum Artifacts {
    /// Default before cargo 1.100. The files of all units in a profile share a few dirs, and
    /// only the hash in their names tells which unit they belong to.
    Legacy { fingerprint_dir: PathBuf },
    /// Default since cargo 1.100. Every unit has a dir of its own.
    Unit(BuildUnit),
}

impl Artifacts {
    /// The dir cargo locks while it uses the artifacts.
    pub fn profile_dir(&self) -> Option<&Path> {
        match self {
            Self::Legacy { fingerprint_dir } => fingerprint_dir.parent(),
            Self::Unit(unit) => unit.profile_dir(),
        }
    }
}

/// `<profile>/build/<package>/<hash>`, holds everything that belongs to one build unit.
#[derive(Debug, PartialEq, Eq, PartialOrd, Ord)]
#[cfg_attr(test, derive(Default))]
pub struct BuildUnit {
    dir: PathBuf,
}

impl BuildUnit {
    fn from_dir(dir: &Path) -> Option<Self> {
        let is_unit = dir.file_name().is_some_and(is_unit_hash)
            && dir
                .ancestors()
                .nth(2)
                .and_then(Path::file_name)
                .is_some_and(|name| name == "build")
            && match dir.join("fingerprint").symlink_metadata() {
                Ok(metadata) => metadata.is_dir(),
                // Everything else fits, so let the sweep report that it can't be read
                // instead of silently leaving it out.
                Err(e) => e.kind() == ErrorKind::PermissionDenied,
            };
        is_unit.then(|| Self {
            dir: dir.to_owned(),
        })
    }

    pub fn dir(&self) -> &Path {
        &self.dir
    }

    pub fn fingerprint_dir(&self) -> PathBuf {
        self.dir.join("fingerprint")
    }

    /// The dir with `build` in it.
    fn profile_dir(&self) -> Option<&Path> {
        self.dir.ancestors().nth(3)
    }
}

fn is_unit_hash(name: &OsStr) -> bool {
    name.to_str()
        .is_some_and(|name| name.len() == 16 && name.chars().all(|c| c.is_ascii_hexdigit()))
}

/// Whether this is a `<profile>/build/<package>` with units in it. The name does not tell: that
/// of a package can end like the `<profile>/build/<package>-<hash>` of a legacy build script.
/// Cargo never puts anything that looks like a unit directly into the latter.
pub fn is_package_dir(dir: &Path) -> bool {
    // If it can't be read it can't be removed either, whatever it is.
    fs::read_dir(dir).is_ok_and(|mut entries| {
        entries.any(|entry| entry.is_ok_and(|entry| BuildUnit::from_dir(&entry.path()).is_some()))
    })
}

/// Whether this is a `<profile>/build/<package>-<hash>` in the legacy layout.
fn is_legacy_build_script_dir(dir: &Path) -> bool {
    dir.file_name()
        .and_then(OsStr::to_str)
        .is_some_and(|name| hash_from_path_name(name).is_some())
        && dir.parent().is_some_and(|parent| {
            parent.file_name().is_some_and(|name| name == "build")
                && parent.with_file_name(".fingerprint").is_dir()
        })
        && !is_package_dir(dir)
}

pub fn find_artifacts(dir: &Path) -> impl Iterator<Item = Artifacts> {
    let mut entries = WalkDir::new(dir).min_depth(1).into_iter();
    std::iter::from_fn(move || loop {
        let Ok(entry) = entries.next()? else {
            continue;
        };
        if entry.file_name() == ".fingerprint" {
            return Some(Artifacts::Legacy {
                fingerprint_dir: entry.into_path(),
            });
        }
        if !entry.file_type().is_dir() {
            continue;
        }
        if is_legacy_build_script_dir(entry.path()) {
            // Same as for units below. It is removed together with the rest of its profile's
            // files that have the same hash.
            entries.skip_current_dir();
            continue;
        }
        if let Some(unit) = BuildUnit::from_dir(entry.path()) {
            // A unit is only valid as a whole. Build scripts can put anything into it,
            // including things that look like artifacts.
            entries.skip_current_dir();
            return Some(Artifacts::Unit(unit));
        }
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use pretty_assertions::assert_eq;
    use tempfile::tempdir;

    const HASH: &str = "0123456789abcdef";

    /// Creates the dirs and returns what is found, relative to the root.
    fn find(dirs: &[&str]) -> Vec<Artifacts> {
        let root = tempdir().unwrap();
        for dir in dirs {
            fs::create_dir_all(root.path().join(dir)).unwrap();
        }
        let relative = |path: &Path| path.strip_prefix(root.path()).unwrap().to_owned();
        let mut found: Vec<_> = find_artifacts(root.path())
            .map(|artifacts| match artifacts {
                Artifacts::Legacy { fingerprint_dir } => legacy(relative(&fingerprint_dir)),
                Artifacts::Unit(unit) => self::unit(relative(unit.dir())),
            })
            .collect();
        found.sort_by_key(|artifacts| format!("{artifacts:?}"));
        found
    }

    fn legacy(fingerprint_dir: impl Into<PathBuf>) -> Artifacts {
        Artifacts::Legacy {
            fingerprint_dir: fingerprint_dir.into(),
        }
    }

    fn unit(dir: impl Into<PathBuf>) -> Artifacts {
        Artifacts::Unit(BuildUnit { dir: dir.into() })
    }

    #[test]
    fn finds_both_layouts_in_every_profile_and_target() {
        assert_eq!(
            find(&[
                "debug/.fingerprint/foo-0123456789abcdef",
                "debug/build/foo-0123456789abcdef/out",
                &format!("debug/build/foo/{HASH}/fingerprint"),
                &format!("wasm32-unknown-unknown/release/build/foo/{HASH}/fingerprint"),
            ]),
            [
                legacy("debug/.fingerprint"),
                unit(format!("debug/build/foo/{HASH}")),
                unit(format!("wasm32-unknown-unknown/release/build/foo/{HASH}")),
            ]
        );
    }

    #[test]
    fn profile_dir_is_the_one_cargo_locks() {
        for artifacts in [
            legacy("target/debug/.fingerprint"),
            unit(format!("target/debug/build/foo/{HASH}")),
        ] {
            assert_eq!(artifacts.profile_dir(), Some(Path::new("target/debug")));
        }
    }

    #[test]
    fn does_not_look_inside_units() {
        assert_eq!(
            find(&[
                &format!("debug/build/foo/{HASH}/fingerprint"),
                &format!("debug/build/foo/{HASH}/out/fingerprint"),
                &format!("debug/build/foo/{HASH}/out/debug/.fingerprint"),
                &format!("debug/build/foo/{HASH}/out/debug/build/bar/{HASH}/fingerprint"),
            ]),
            [unit(format!("debug/build/foo/{HASH}"))]
        );
    }

    #[test]
    fn does_not_look_inside_legacy_build_script_output() {
        assert_eq!(
            find(&[
                "debug/.fingerprint",
                &format!("debug/build/foo-{HASH}/out/debug/.fingerprint"),
                &format!("debug/build/foo-{HASH}/out/debug/build/bar/{HASH}/fingerprint"),
            ]),
            [legacy("debug/.fingerprint")]
        );
    }

    #[test]
    fn finds_units_of_a_package_that_is_named_like_a_legacy_unit() {
        assert_eq!(
            find(&[
                "debug/.fingerprint",
                &format!("debug/build/foo-{HASH}/{HASH}/fingerprint"),
            ]),
            [
                legacy("debug/.fingerprint"),
                unit(format!("debug/build/foo-{HASH}/{HASH}")),
            ]
        );
    }

    #[test]
    fn ignores_what_only_resembles_a_unit() {
        assert_eq!(
            find(&[
                "debug/fingerprint",
                "debug/build/foo-0123456789abcdef/out/fingerprint",
                // Not a hash
                "debug/build/foo/bar/fingerprint",
                // No fingerprint
                &format!("debug/build/foo/{HASH}/out"),
                // Not in `build`
                &format!("debug/other/foo/{HASH}/fingerprint"),
            ]),
            []
        );
    }
}
