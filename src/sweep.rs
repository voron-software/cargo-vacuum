//! Applies rules to a target or build dir.
//!
//! All the rules are turned into one [`Plan`] before anything gets removed. A dry run makes the
//! same plan, so it is accurate even for rules that depend on what the previous ones remove.

use anyhow::{Error, Result};
use log::{debug, info, warn};
use std::{
    collections::{BTreeMap, HashMap, HashSet},
    fs::{self, remove_dir, remove_dir_all, remove_file},
    io::ErrorKind,
    path::{Path, PathBuf},
    time::{Duration, SystemTime},
};
use walkdir::WalkDir;

use crate::{
    fingerprint::{
        built_with_any_of, hash_from_path_name, last_used_time, load_all_fingerprints_built_with,
        load_all_fingerprints_by_time, load_all_fingerprints_newer_than,
    },
    layout::{find_artifacts, Artifacts, BuildUnit},
    lock::{try_lock_profile, ProfileLock, TryLock},
};

#[derive(Debug, Clone, Copy, PartialEq)]
pub enum Mode {
    DryRun,
    Remove,
}

/// A [`Rule`](crate::rules::Rule) with everything that is needed to apply it.
#[derive(Debug)]
pub enum Criterion {
    UnusedFor(Duration),
    /// Hashes of the `rustc` versions to keep
    NotBuiltWith(HashSet<u64>),
    MaxSize(u64),
}

/// Sweeps the target or build dir and returns how many bytes that did, or would, free.
pub fn sweep(root: &Path, criteria: &[Criterion], mode: Mode) -> Result<u64> {
    let profiles = find_profiles(root);
    let (profiles, _locks, excluded_size) = match mode {
        Mode::DryRun => (profiles, vec![], 0),
        Mode::Remove => lock_profiles(profiles),
    };

    let now = SystemTime::now();
    let plan =
        criteria
            .iter()
            .try_fold(Plan::new(profiles), |plan, criterion| match criterion {
                Criterion::UnusedFor(duration) => {
                    debug!("cleaning: {:?} with remove_older_than", root);
                    plan.remove_older_than(*duration, now)
                }
                Criterion::NotBuiltWith(rustc_hashes) => {
                    debug!("cleaning: {:?} with remove_not_built_with", root);
                    plan.remove_not_built_with(rustc_hashes)
                }
                Criterion::MaxSize(size) => {
                    debug!("cleaning: {:?} with remove_older_until_fits", root);
                    let current_size = total_disk_space_dir(root).saturating_sub(excluded_size);
                    plan.remove_older_until_fits(current_size, *size, now)
                }
            })?;
    plan.execute(mode)
}

/// By profile dir, which is what cargo locks.
type Profiles = BTreeMap<PathBuf, Vec<Artifacts>>;

fn find_profiles(root: &Path) -> Profiles {
    let mut profiles = Profiles::new();
    for artifacts in find_artifacts(root) {
        if let Some(dir) = artifacts.profile_dir() {
            profiles.entry(dir.to_owned()).or_default().push(artifacts);
        }
    }
    profiles
}

/// Returns the profiles that could be locked and the size of the others. That size is left out
/// of the limit for `--maxsize`. The others must not lose more because of a build that may
/// still be writing, and the next sweep takes care of what is left.
fn lock_profiles(profiles: Profiles) -> (Profiles, Vec<ProfileLock>, u64) {
    let mut locked = Profiles::new();
    let mut locks = vec![];
    let mut excluded_size = 0;
    for (dir, artifacts) in profiles {
        match try_lock_profile(&dir) {
            Ok(TryLock::Locked(lock)) => {
                locks.push(lock);
                locked.insert(dir, artifacts);
                continue;
            }
            Ok(TryLock::InUse) => warn!("build in progress, skipped: \"{}\"", dir.display()),
            Err(e) => warn!(
                "Skipped, because it can't be locked: \"{}\" {e:#}",
                dir.display()
            ),
        }
        excluded_size += total_disk_space_dir(&dir);
    }
    (locked, locks, excluded_size)
}

/// Which files of a profile with the legacy layout stay. Only covers files with a hash in their
/// name, others are never removed.
#[derive(Debug, Clone, PartialEq)]
enum Keep {
    Everything,
    /// Those with one of these hashes. This also removes files that have no fingerprint.
    Only(HashSet<String>),
}

impl Keep {
    fn contains(&self, hash: &str) -> bool {
        match self {
            Self::Everything => true,
            Self::Only(hashes) => hashes.contains(hash),
        }
    }

    /// Keeps what both would keep.
    fn and(self, hashes: HashSet<String>) -> Self {
        Self::Only(match self {
            Self::Everything => hashes,
            Self::Only(previous) => previous.intersection(&hashes).cloned().collect(),
        })
    }
}

#[derive(Debug)]
struct LegacyProfile {
    fingerprint_dir: PathBuf,
    keep: Keep,
}

impl LegacyProfile {
    fn dir(&self) -> &Path {
        self.fingerprint_dir
            .parent()
            .unwrap_or(&self.fingerprint_dir)
    }

    fn to_remove(&self) -> Result<Vec<HashedEntry>> {
        Ok(match &self.keep {
            Keep::Everything => vec![],
            keep => hashed_entries_in_a_profile(self.dir())?
                .into_iter()
                .filter(|entry| !keep.contains(&entry.hash))
                .collect(),
        })
    }
}

/// What to keep and remove. Nothing happens to the files before [`Plan::execute`].
#[derive(Debug, Default)]
struct Plan {
    legacy: Vec<LegacyProfile>,
    keep: Vec<BuildUnit>,
    remove: Vec<BuildUnit>,
}

impl Plan {
    fn new(profiles: Profiles) -> Self {
        let mut plan = Self::default();
        for artifacts in profiles.into_values().flatten() {
            match artifacts {
                Artifacts::Legacy { fingerprint_dir } => plan.legacy.push(LegacyProfile {
                    fingerprint_dir,
                    keep: Keep::Everything,
                }),
                Artifacts::Unit(unit) => plan.keep.push(unit),
            }
        }
        plan
    }

    fn keep_only(
        mut self,
        legacy_hashes: impl Fn(&Path) -> Result<HashSet<String>>,
        keep_unit: impl Fn(&BuildUnit) -> bool,
    ) -> Result<Self> {
        self.legacy = self
            .legacy
            .into_iter()
            .map(|profile| {
                let hashes = legacy_hashes(&profile.fingerprint_dir)?;
                Ok(LegacyProfile {
                    keep: profile.keep.and(hashes),
                    ..profile
                })
            })
            .collect::<Result<_>>()?;
        let (keep, remove): (Vec<_>, Vec<_>) = self.keep.into_iter().partition(keep_unit);
        self.keep = keep;
        self.remove.extend(remove);
        Ok(self)
    }

    fn remove_older_than(self, duration: Duration, now: SystemTime) -> Result<Self> {
        self.keep_only(
            |fingerprint_dir| load_all_fingerprints_newer_than(fingerprint_dir, &duration, now),
            |unit| unit_last_used(unit, now).is_none_or(|last_used| last_used < duration),
        )
    }

    fn remove_not_built_with(self, rustc_hashes: &HashSet<u64>) -> Result<Self> {
        self.keep_only(
            |fingerprint_dir| load_all_fingerprints_built_with(fingerprint_dir, rustc_hashes),
            |unit| built_with_any_of(&unit.fingerprint_dir(), rustc_hashes),
        )
    }

    fn planned_size(&self) -> Result<u64> {
        let units: u64 = self
            .remove
            .iter()
            .map(|unit| total_disk_space_dir(unit.dir()))
            .sum();
        self.legacy.iter().try_fold(units, |total, profile| {
            let entries = profile.to_remove()?;
            Ok(total + entries.iter().map(|entry| entry.size).sum::<u64>())
        })
    }

    fn remove_older_until_fits(
        mut self,
        current_size: u64,
        target_size: u64,
        now: SystemTime,
    ) -> Result<Self> {
        let starting_size = current_size.saturating_sub(self.planned_size()?);
        if starting_size <= target_size {
            // already below target
            return Ok(self);
        }
        let size_to_remove = starting_size - target_size;
        debug!("size_to_remove: {:?}", size_to_remove);

        let mut candidates = vec![];
        for profile in &self.legacy {
            let sizes = total_disk_space_in_a_profile(profile.dir())?;
            for (last_used, hash) in load_all_fingerprints_by_time(&profile.fingerprint_dir, now)? {
                if profile.keep.contains(&hash) {
                    candidates.push(Candidate {
                        last_used,
                        size: *(sizes.get(&hash).unwrap_or(&0)),
                        source: Source::Legacy {
                            fingerprint_dir: profile.fingerprint_dir.clone(),
                            hash,
                        },
                    });
                }
            }
        }
        let mut keep_units = vec![];
        for unit in self.keep {
            match unit_last_used(&unit, now) {
                Some(last_used) => candidates.push(Candidate {
                    last_used,
                    size: total_disk_space_dir(unit.dir()),
                    source: Source::Unit(unit),
                }),
                None => keep_units.push(unit),
            }
        }

        let (remove, keep) = select_oldest(candidates, size_to_remove);

        if let Some(oldest_kept) = keep.first() {
            // TODO: consider formatting better for printing
            info!("Removing older than: {:?}", oldest_kept.last_used);
        }

        let mut keep_legacy: HashMap<PathBuf, HashSet<String>> = HashMap::new();
        for candidate in keep {
            match candidate.source {
                Source::Legacy {
                    fingerprint_dir,
                    hash,
                } => {
                    keep_legacy.entry(fingerprint_dir).or_default().insert(hash);
                }
                Source::Unit(unit) => keep_units.push(unit),
            }
        }
        for profile in &mut self.legacy {
            // Nothing to keep is the default, so that files without a fingerprint get removed.
            profile.keep = Keep::Only(
                keep_legacy
                    .remove(&profile.fingerprint_dir)
                    .unwrap_or_default(),
            );
        }
        self.keep = keep_units;
        self.remove
            .extend(remove.into_iter().filter_map(|c| match c.source {
                Source::Unit(unit) => Some(unit),
                Source::Legacy { .. } => None,
            }));
        Ok(self)
    }

    /// Returns the amount of disk space that was, or in a dry run would be, freed.
    fn execute(self, mode: Mode) -> Result<u64> {
        let mut total_disk_space = 0;
        let changed = |profile: &&LegacyProfile| profile.keep != Keep::Everything;
        for profile in self.legacy.iter().filter(changed) {
            debug!(
                "cleaning: {:?} with remove_not_built_with_in_a_profile",
                profile.dir()
            );
            for entry in profile.to_remove()? {
                total_disk_space += remove(&entry.path, entry.size, mode);
            }
        }
        for unit in &self.remove {
            let dir = unit.dir();
            total_disk_space += remove(dir, total_disk_space_dir(dir), mode);
            // Don't leave an empty dir behind for every package that is no longer used. This
            // fails if the package has other units, which is what we want.
            if let (Mode::Remove, Some(package_dir)) = (mode, dir.parent()) {
                let _ = remove_dir(package_dir);
            }
        }
        Ok(total_disk_space)
    }
}

/// Returns how much of the size was, or in a dry run would be, freed.
fn remove(path: &Path, size: u64, mode: Mode) -> u64 {
    if mode == Mode::DryRun {
        debug!("Would remove: {:?}", path);
        return size;
    }
    let result = path.symlink_metadata().and_then(|metadata| {
        if metadata.is_dir() {
            remove_dir_all(path)
        } else {
            remove_file(path)
        }
    });
    match result {
        Ok(()) => {
            debug!("Successfully removed: {:?}", path);
            size
        }
        // Removed together with a dir that it was in, which is where its size was counted.
        Err(e) if e.kind() == ErrorKind::NotFound && path.symlink_metadata().is_err() => 0,
        Err(e) => {
            warn!("Failed to remove: \"{}\" {e}", path.display());
            size.saturating_sub(total_disk_space_dir(path))
        }
    }
}

/// `None` if it can't be determined, for example because of missing permissions.
/// Units are independent of each other, so that is no reason not to sweep the others.
fn unit_last_used(unit: &BuildUnit, now: SystemTime) -> Option<Duration> {
    last_used_time(&unit.fingerprint_dir(), now)
        .map_err(|e| warn!("Skipping unreadable unit: \"{}\" {e}", unit.dir().display()))
        .ok()
}

fn total_disk_space_dir(dir: &Path) -> u64 {
    WalkDir::new(dir)
        .into_iter()
        .filter_map(|entry| entry.ok())
        .filter_map(|entry| entry.metadata().ok())
        .filter(|metadata| metadata.is_file())
        .fold(0, |acc, m| acc + m.len())
}

/// A file or dir that belongs to the unit with the hash.
#[derive(Debug)]
struct HashedEntry {
    hash: String,
    path: PathBuf,
    size: u64,
}

fn hashed_entries_in_a_profile(dir: &Path) -> Result<Vec<HashedEntry>> {
    // examples is just final artifacts not tracked by fingerprint so skip that one.
    // incremental is not tracked by fingerprint so skip that one.
    // `native` isn't generated by cargo since 1.37.0
    let native_dir = Some(dir.join("native")).filter(|native_dir| native_dir.exists());
    let dirs = [dir.join("build"), dir.join("deps")]
        .into_iter()
        .chain(native_dir)
        // The fingerprints are last, without them the rest could not be attributed anymore if
        // the sweep gets interrupted.
        .chain([dir.to_owned(), dir.join(".fingerprint")]);

    let mut entries = vec![];
    for dir in dirs {
        for entry in fs::read_dir(dir)? {
            let entry = entry?;
            let name = entry.file_name();
            let Some(hash) = hash_from_path_name(&name.to_string_lossy()).map(str::to_owned) else {
                continue;
            };
            let metadata = entry.metadata()?;
            let path = entry.path();
            let size = if metadata.is_dir() {
                total_disk_space_dir(&path)
            } else {
                metadata.len()
            };
            entries.push(HashedEntry { hash, path, size });
        }
    }
    Ok(entries)
}

fn total_disk_space_in_a_profile(dir: &Path) -> Result<HashMap<String, u64>, Error> {
    debug!("Sizing: {:?} with total_disk_space_in_a_profile", dir);
    let mut total_disk_space = HashMap::new();
    for entry in hashed_entries_in_a_profile(dir)? {
        *total_disk_space.entry(entry.hash).or_default() += entry.size;
    }
    Ok(total_disk_space)
}

/// Something `--maxsize` can remove.
// Sorts from recently used to old, because `last_used` is the first field.
#[derive(Debug, PartialEq, Eq, PartialOrd, Ord)]
struct Candidate {
    last_used: Duration,
    size: u64,
    source: Source,
}

#[derive(Debug, PartialEq, Eq, PartialOrd, Ord)]
enum Source {
    Legacy {
        fingerprint_dir: PathBuf,
        hash: String,
    },
    Unit(BuildUnit),
}

/// Splits into what to remove and what to keep, both with the oldest first.
fn select_oldest(
    mut candidates: Vec<Candidate>,
    size_to_remove: u64,
) -> (Vec<Candidate>, Vec<Candidate>) {
    candidates.sort_unstable_by(|a, b| b.cmp(a));

    let mut removed = 0;
    candidates.into_iter().partition(|candidate| {
        let remove = match candidate.source {
            // Stops short of the target size and goes on with newer, smaller artifacts. That
            // is how cargo-sweep has always treated this layout.
            Source::Legacy { .. } => removed + candidate.size < size_to_remove,
            Source::Unit(_) => removed < size_to_remove,
        };
        if remove {
            removed += candidate.size;
        }
        remove
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use pretty_assertions::assert_eq;

    /// Ages and sizes of what gets removed
    fn removed(
        source: impl Fn() -> Source,
        candidates: &[(u64, u64)],
        size_to_remove: u64,
    ) -> Vec<(u64, u64)> {
        let candidates = candidates
            .iter()
            .map(|&(age, size)| Candidate {
                last_used: Duration::from_secs(age),
                size,
                source: source(),
            })
            .collect();
        let (remove, _keep) = select_oldest(candidates, size_to_remove);
        remove
            .iter()
            .map(|c| (c.last_used.as_secs(), c.size))
            .collect()
    }

    #[test]
    fn test_select_oldest_units() {
        let unit = || Source::Unit(BuildUnit::default());
        let candidates = [(1, 10), (3, 50), (2, 40)];

        assert_eq!(removed(unit, &candidates, 0), []);
        assert_eq!(removed(unit, &candidates, 1), [(3, 50)]);
        assert_eq!(removed(unit, &candidates, 50), [(3, 50)]);
        assert_eq!(removed(unit, &candidates, 51), [(3, 50), (2, 40)]);
        assert_eq!(
            removed(unit, &candidates, 1000),
            [(3, 50), (2, 40), (1, 10)]
        );
    }

    #[test]
    fn test_select_oldest_legacy() {
        let legacy = || Source::Legacy {
            fingerprint_dir: ".fingerprint".into(),
            hash: "0123456789abcdef".into(),
        };
        let candidates = [(1, 10), (3, 50), (2, 40)];

        assert_eq!(removed(legacy, &candidates, 50), [(2, 40)]);
        assert_eq!(removed(legacy, &candidates, 51), [(3, 50)]);
        assert_eq!(
            removed(legacy, &candidates, 1000),
            [(3, 50), (2, 40), (1, 10)]
        );
    }

    #[test]
    fn test_keep_only_what_every_rule_keeps() {
        let hashes = |hashes: &[&str]| hashes.iter().map(ToString::to_string).collect();

        let keep = Keep::Everything;
        assert!(keep.contains("a"));
        let keep = keep.and(hashes(&["a", "b"])).and(hashes(&["b", "c"]));

        assert_eq!(keep, Keep::Only(hashes(&["b"])));
    }
}
