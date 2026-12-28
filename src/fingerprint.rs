#![allow(deprecated)]
use anyhow::{bail, Context, Error};
use log::trace;
use log::{debug, info, warn};
use rustc_stable_hash::StableSipHasher128 as StableHasher;
use serde_derive::Deserialize;
use serde_json::from_str;
use std::{
    collections::{HashMap, HashSet},
    fs::{self, remove_dir, remove_dir_all, remove_file, File},
    hash::{Hash, Hasher, SipHasher},
    io::prelude::*,
    path::{Path, PathBuf},
    process::Command,
    time::{Duration, SystemTime},
};
use walkdir::WalkDir;

use crate::layout::{find_artifacts, Artifacts, BuildUnit};

/// This has to match the way Cargo hashes a rustc version.
/// As such it is copied from Cargos code.
fn hash_u64<H: Hash>(hashable: &H) -> u64 {
    let mut hasher = StableHasher::new();
    hashable.hash(&mut hasher);
    Hasher::finish(&hasher)
}
/// This version of the hash was used prior to Rust 1.85.0.
fn hash_u64_old<H: Hash>(hashable: &H) -> u64 {
    let mut hasher = SipHasher::new_with_keys(0, 0);
    hashable.hash(&mut hasher);
    hasher.finish()
}

/// This has to match the way Cargo stores a rustc version in a fingerprint file.
#[derive(Deserialize, Debug)]
struct Fingerprint {
    rustc: u64,
}

/// the files and folder tracked by fingerprint have the form `({prefix}-)?{name}-{16 char hex hash}(.{extension})?`
/// this returns `Some({hex hash})` if it is of that form and `None` otherwise.
fn hash_from_path_name(filename: &str) -> Option<&str> {
    // maybe just use regex
    let name = filename.split('.').next().unwrap();
    let hash = name.rsplit('-').next().unwrap();
    if hash.len() == name.len() {
        // we did not find a dash, it cant be a fingerprint matched file.
        return None;
    }
    if !hash.chars().all(|x| x.is_ascii_hexdigit()) {
        // we found a non hex char, it cant be a fingerprint matched file.
        return None;
    }
    if hash.len() != 16 {
        // the hash part is the wrong length.
        // It is not a fingerprint just a project with an unfortunate name.
        return None;
    }
    Some(hash)
}

impl Fingerprint {
    /// Attempts to load the the Fingerprint data for a given fingerprint directory.
    fn load(fingerprint_dir: &Path) -> Result<Self, Error> {
        for entry in fs::read_dir(fingerprint_dir)? {
            let path = entry?.path();
            if let Some(ext) = path.extension() {
                if ext == "json" {
                    let mut file = File::open(&path)?;
                    let mut contents = String::new();
                    file.read_to_string(&mut contents)?;
                    if let Ok(fing) = from_str(&contents) {
                        return Ok(fing);
                    }
                }
            }
        }
        bail!("did not fine a fingerprint file in {:?}", fingerprint_dir)
    }
}

fn load_all_fingerprints_built_with(
    fingerprint_dir: &Path,
    installed_rustc: &HashSet<u64>,
) -> Result<HashSet<String>, Error> {
    assert_eq!(
        fingerprint_dir
            .file_name()
            .expect("load takes the path to a .fingerprint directory"),
        ".fingerprint"
    );
    let mut keep = HashSet::new();
    for entry in fs::read_dir(fingerprint_dir)? {
        let path = entry?.path();
        if path.is_dir() {
            let f = Fingerprint::load(&path).map(|f| installed_rustc.contains(&f.rustc));
            // we default to keeping, as there are files that dont have the data we need.
            if f.unwrap_or(true) {
                let name = path.file_name().unwrap().to_string_lossy();
                if let Some(hash) = hash_from_path_name(&name) {
                    keep.insert(hash.to_string());
                }
            }
        }
    }
    trace!("Hashs to keep: {:#?}", keep);
    Ok(keep)
}

/// `now` has to be the same for everything that gets compared. Otherwise the time it takes to
/// look at the artifacts changes their order, and a dry run can differ from the actual run.
fn last_used_time(fingerprint_dir: &Path, now: SystemTime) -> Result<Duration, Error> {
    let mut best = Duration::from_secs(3_155_760_000); // 100 years!
    for entry in fs::read_dir(fingerprint_dir)? {
        let accessed = now
            .duration_since(entry?.metadata()?.accessed()?)
            .unwrap_or(Duration::from_secs(0));
        if accessed < best {
            best = accessed;
        }
    }
    Ok(best)
}

fn load_all_fingerprints_by_time(
    fingerprint_dir: &Path,
    now: SystemTime,
) -> Result<Vec<(Duration, String)>, Error> {
    assert_eq!(
        fingerprint_dir
            .file_name()
            .expect("load takes the path to a .fingerprint directory"),
        ".fingerprint"
    );
    let mut keep = vec![];
    for entry in fs::read_dir(fingerprint_dir)? {
        let path = entry?.path();
        if path.is_dir() {
            let last_used = last_used_time(&path, now)?;
            let name = path.file_name().unwrap().to_string_lossy();
            if let Some(hash) = hash_from_path_name(&name) {
                keep.push((last_used, hash.to_string()));
            }
        }
    }
    keep.sort_unstable();
    debug!("Hashs by time: {:#?}", keep);
    Ok(keep)
}

fn load_all_fingerprints_newer_than(
    fingerprint_dir: &Path,
    keep_duration: &Duration,
    now: SystemTime,
) -> Result<HashSet<String>, Error> {
    assert_eq!(
        fingerprint_dir
            .file_name()
            .expect("load takes the path to a .fingerprint directory"),
        ".fingerprint"
    );
    let mut keep = HashSet::new();
    for entry in fs::read_dir(fingerprint_dir)? {
        let path = entry?.path();
        if path.is_dir() && last_used_time(&path, now)? < *keep_duration {
            let name = path.file_name().unwrap().to_string_lossy();
            if let Some(hash) = hash_from_path_name(&name) {
                keep.insert(hash.to_string());
            }
        }
    }
    trace!("Hashs to keep: {:#?}", keep);
    Ok(keep)
}

fn total_disk_space_dir(dir: &Path) -> u64 {
    WalkDir::new(dir)
        .into_iter()
        .filter_map(|entry| entry.ok())
        .filter_map(|entry| entry.metadata().ok())
        .filter(|metadata| metadata.is_file())
        .fold(0, |acc, m| acc + m.len())
}

fn total_disk_space_by_hash_in_a_dir(
    dir: &Path,
    disk_space: &mut HashMap<String, u64>,
) -> Result<(), Error> {
    for entry in fs::read_dir(dir)? {
        let entry = entry?;
        let metadata = entry.metadata()?;
        let path = entry.path();
        let name = path
            .file_name()
            .expect("folders in a directory don't have a name!?")
            .to_string_lossy();

        if let Some(hash) = hash_from_path_name(&name) {
            *disk_space.entry(hash.to_owned()).or_default() += if path.is_file() {
                metadata.len()
            } else if path.is_dir() {
                total_disk_space_dir(&path)
            } else {
                panic!("what type is it!")
            };
        }
    }
    Ok(())
}

fn remove_not_matching_in_a_dir(
    dir: &Path,
    keep: &HashSet<String>,
    dry_run: bool,
) -> Result<u64, Error> {
    let mut total_disk_space = 0;
    for entry in fs::read_dir(dir)? {
        let entry = entry?;
        let metadata = entry.metadata()?;
        let path = entry.path();
        let name = path
            .file_name()
            .expect("folders in a directory don't have a name!?")
            .to_string_lossy();
        if let Some(hash) = hash_from_path_name(&name) {
            if !keep.contains(hash) {
                if path.is_file() {
                    total_disk_space += metadata.len();
                    if !dry_run {
                        match remove_file(&path) {
                            Ok(_) => debug!("Successfully removed: {:?}", &path),
                            Err(e) => warn!("Failed to remove: {:?} {}", &path, e),
                        };
                    } else {
                        debug!("Would remove: {:?}", &path);
                    }
                } else if path.is_dir() {
                    total_disk_space += total_disk_space_dir(&path);
                    if !dry_run {
                        match remove_dir_all(&path) {
                            Ok(_) => debug!("Successfully removed: {:?}", &path),
                            Err(e) => warn!("Failed to remove: {:?} {}", &path, e),
                        };
                    } else {
                        debug!("Would remove: {:?}", &path);
                    }
                }
            }
        }
    }
    Ok(total_disk_space)
}

fn total_disk_space_in_a_profile(dir: &Path) -> Result<HashMap<String, u64>, Error> {
    debug!("Sizing: {:?} with total_disk_space_in_a_profile", dir);
    let mut total_disk_space = HashMap::new();
    total_disk_space_by_hash_in_a_dir(&dir.join(".fingerprint"), &mut total_disk_space)?;
    total_disk_space_by_hash_in_a_dir(&dir.join("build"), &mut total_disk_space)?;
    total_disk_space_by_hash_in_a_dir(&dir.join("deps"), &mut total_disk_space)?;
    // examples is just final artifacts not tracked by fingerprint so skip that one.
    // incremental is not tracked by fingerprint so skip that one.
    // `native` isn't generated by cargo since 1.37.0
    let native_dir = dir.join("native");
    if native_dir.exists() {
        total_disk_space_by_hash_in_a_dir(&native_dir, &mut total_disk_space)?;
    }
    total_disk_space_by_hash_in_a_dir(dir, &mut total_disk_space)?;
    Ok(total_disk_space)
}

fn remove_not_built_with_in_a_profile(
    dir: &Path,
    keep: &HashSet<String>,
    dry_run: bool,
) -> Result<u64, Error> {
    debug!(
        "cleaning: {:?} with remove_not_built_with_in_a_profile",
        dir
    );
    let mut total_disk_space = 0;
    total_disk_space += remove_not_matching_in_a_dir(&dir.join("build"), keep, dry_run)?;
    total_disk_space += remove_not_matching_in_a_dir(&dir.join("deps"), keep, dry_run)?;
    // examples is just final artifacts not tracked by fingerprint so skip that one.
    // incremental is not tracked by fingerprint so skip that one.
    // `native` isn't generated by cargo since 1.37.0
    let native_dir = dir.join("native");
    if native_dir.exists() {
        total_disk_space += remove_not_matching_in_a_dir(&native_dir, keep, dry_run)?;
    }
    total_disk_space += remove_not_matching_in_a_dir(dir, keep, dry_run)?;
    total_disk_space += remove_not_matching_in_a_dir(&dir.join(".fingerprint"), keep, dry_run)?;
    Ok(total_disk_space)
}

/// Returns the amount of disk space that was, or in a dry run would be, freed.
fn remove_unit(unit: &BuildUnit, dry_run: bool) -> u64 {
    let dir = unit.dir();
    let size = total_disk_space_dir(dir);
    if dry_run {
        debug!("Would remove: {:?}", dir);
        return size;
    }
    match remove_dir_all(dir) {
        Ok(()) => {
            debug!("Successfully removed: {:?}", dir);
            // Don't leave an empty dir behind for every package that is no longer used. This
            // fails if the package has other units, which is what we want.
            if let Some(package_dir) = dir.parent() {
                let _ = remove_dir(package_dir);
            }
            size
        }
        Err(e) => {
            warn!("Failed to remove: {:?} {}", dir, e);
            size.saturating_sub(total_disk_space_dir(dir))
        }
    }
}

/// `None` if it can't be determined, for example because a concurrent build changes the unit.
/// Units are independent of each other, so that is no reason not to sweep the others.
fn unit_last_used(unit: &BuildUnit, now: SystemTime) -> Option<Duration> {
    last_used_time(&unit.fingerprint_dir(), now)
        .map_err(|e| warn!("Skipping unreadable unit: {:?} {}", unit.dir(), e))
        .ok()
}

fn unit_built_with(unit: &BuildUnit, rustc_hashes: &HashSet<u64>) -> bool {
    Fingerprint::load(&unit.fingerprint_dir())
        .map(|f| rustc_hashes.contains(&f.rustc))
        // we default to keeping, as there are files that dont have the data we need.
        .unwrap_or(true)
}

fn is_custom_toolchain(toolchain: &str) -> bool {
    if toolchain.is_empty() {
        // unsure
        return false;
    }

    let is_named_channel = ["stable", "beta", "nightly"].iter().any(|channel| {
        toolchain == *channel || toolchain.starts_with(&(channel.to_string() + "-"))
    });
    if is_named_channel {
        return false;
    }

    // versioned toolchain: 1.60 or 1.60.0
    let first_segment = toolchain
        .split_once('-')
        .map_or(toolchain, |(first, _)| first);
    let mut number_segments = 0;
    let all_numbers = first_segment.split('.').all(|s| {
        number_segments += 1;
        !s.is_empty() && s.chars().all(|c| c.is_ascii_digit())
    });
    let is_versioned_toolchain = all_numbers && (number_segments == 2 || number_segments == 3);

    !is_versioned_toolchain
}

fn lookup_from_names(
    iter: impl Iterator<Item = Option<impl AsRef<str>>>,
) -> Result<HashSet<u64>, Error> {
    let mut toolchain_set = HashSet::new();
    // Some fingerprints made to track the output of build scripts claim to have been built with a rust that hashes to 0.
    // This can be fixed in cargo, but for now this makes sure we don't clean the files.
    toolchain_set.insert(0);
    for x in iter {
        let args = x
            .as_ref()
            .into_iter()
            .map(|toolchain| format!("+{}", toolchain.as_ref()))
            .chain(Some("-vV".to_string()));
        let out = Command::new("rustc")
            .args(args)
            .output()
            .context("failed to run `rustc`")?;

        if !out.status.success() {
            let toolchain = x.as_ref().map_or("", |t| t.as_ref());
            if is_custom_toolchain(toolchain) {
                continue;
            }

            let err = if out.stdout.is_empty() {
                out.stderr
            } else {
                if !out.stderr.is_empty() {
                    warn!(
                        "stderr from rustc: {}",
                        String::from_utf8_lossy(&out.stderr)
                    );
                }
                out.stdout
            };
            bail!(
                "failed to determine fingerprint for toolchain {}: {}",
                toolchain,
                String::from_utf8_lossy(&err).to_string()
            );
        }
        toolchain_set.insert(hash_u64(&String::from_utf8_lossy(&out.stdout)));
        toolchain_set.insert(hash_u64_old(&String::from_utf8_lossy(&out.stdout)));
    }
    Ok(toolchain_set)
}

fn rustup_toolchain_list() -> Option<Vec<String>> {
    let out = Command::new("rustup").args(["toolchain", "list"]).output();

    match out {
        Ok(out) if out.status.success() => {
            let res = String::from_utf8_lossy(&out.stdout)
                .split('\n')
                .filter_map(|x| x.split_whitespace().next())
                .map(|x| x.trim().to_owned())
                .collect::<Vec<String>>();

            Some(res)
        }

        // Ouch, rustup was not available or something.
        // Let's just fallback to the bare `rustc` and hope for the best.
        _ => None,
    }
}

pub fn hash_toolchains(rust_versions: Option<&Vec<String>>) -> Result<HashSet<u64>, Error> {
    let hashed_versions = if let Some(versions) = rust_versions {
        info!("Using specified installed toolchains: {:?}", versions);

        // Validate that the CLI provided toolchains exist
        {
            let Some(detected_toolchains) = rustup_toolchain_list() else {
                bail!(
                    "Failed to read output of `rustup toolchain list` to check if toolchains exist"
                );
            };

            let inexistent_toolchain = versions
                .iter()
                .find(|version| !detected_toolchains.contains(version));

            if let Some(inexistent_toolchain) = inexistent_toolchain {
                bail!(
                    "The provided toolchain {inexistent_toolchain} doens't exist, and could not be found in the output of `rustup toolchain list`, available toolchains are:\n {detected_toolchains:#?}"
                );
            }
        }

        lookup_from_names(versions.iter().map(Some))?
    } else {
        match rustup_toolchain_list() {
            Some(list) => {
                info!("Using all installed toolchains: {:?}", list);
                lookup_from_names(list.iter().map(Some))?
            }
            None => {
                info!("Couldn't identify the installed toolchains, using bare `rustc` call");
                let list: Vec<Option<String>> = vec![None];
                lookup_from_names(list.into_iter())?
            }
        }
    };

    Ok(hashed_versions)
}

pub fn remove_not_built_with(
    dir: &Path,
    hashed_rust_version_to_keep: &HashSet<u64>,
    dry_run: bool,
) -> Result<u64, Error> {
    debug!("cleaning: {:?} with remove_not_built_with", dir);
    let mut total_disk_space = 0;
    for artifacts in find_artifacts(dir) {
        total_disk_space += match artifacts {
            Artifacts::Legacy { fingerprint_dir } => {
                let keep = load_all_fingerprints_built_with(
                    &fingerprint_dir,
                    hashed_rust_version_to_keep,
                )?;
                remove_not_built_with_in_a_profile(
                    fingerprint_dir.parent().unwrap(),
                    &keep,
                    dry_run,
                )?
            }
            Artifacts::Unit(unit) if unit_built_with(&unit, hashed_rust_version_to_keep) => 0,
            Artifacts::Unit(unit) => remove_unit(&unit, dry_run),
        };
    }
    Ok(total_disk_space)
}

/// Attempts to sweep the cargo project located at the given path,
/// keeping only files which have been accessed within the given duration.
/// Dry specifies if files should actually be removed or not.
/// Returns a list of the deleted file/dir paths.
pub fn remove_older_than(
    path: &Path,
    keep_duration: &Duration,
    dry_run: bool,
) -> Result<u64, Error> {
    debug!("cleaning: {:?} with remove_older_than", path);
    let now = SystemTime::now();
    let mut total_disk_space = 0;

    for artifacts in find_artifacts(path) {
        total_disk_space += match artifacts {
            Artifacts::Legacy { fingerprint_dir } => {
                let keep = load_all_fingerprints_newer_than(&fingerprint_dir, keep_duration, now)?;
                remove_not_built_with_in_a_profile(
                    fingerprint_dir.parent().unwrap(),
                    &keep,
                    dry_run,
                )?
            }
            Artifacts::Unit(unit) => match unit_last_used(&unit, now) {
                Some(last_used) if last_used >= *keep_duration => remove_unit(&unit, dry_run),
                _ => 0,
            },
        };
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

pub fn remove_older_until_fits(path: &Path, target_size: u64, dry_run: bool) -> Result<u64, Error> {
    debug!("cleaning: {:?} with remove_older_until_fits", path);
    let starting_size = total_disk_space_dir(path);
    if starting_size <= target_size {
        // already below target
        return Ok(0);
    }
    let size_to_remove = starting_size - target_size;
    debug!("size_to_remove: {:?}", size_to_remove);

    let now = SystemTime::now();
    let mut candidates: Vec<Candidate> = vec![];
    // Keeps track of what needs to be kept per legacy fingerprint dir. Starts with keeping
    // nothing, so that files without a fingerprint get removed too.
    let mut keep_legacy: HashMap<PathBuf, HashSet<String>> = HashMap::new();

    for artifacts in find_artifacts(path) {
        match artifacts {
            Artifacts::Legacy { fingerprint_dir } => {
                let sizes = total_disk_space_in_a_profile(fingerprint_dir.parent().unwrap())?;
                for (last_used, hash) in load_all_fingerprints_by_time(&fingerprint_dir, now)? {
                    candidates.push(Candidate {
                        last_used,
                        size: *(sizes.get(&hash).unwrap_or(&0)),
                        source: Source::Legacy {
                            fingerprint_dir: fingerprint_dir.clone(),
                            hash,
                        },
                    });
                }
                keep_legacy.insert(fingerprint_dir, HashSet::new());
            }
            Artifacts::Unit(unit) => {
                if let Some(last_used) = unit_last_used(&unit, now) {
                    candidates.push(Candidate {
                        last_used,
                        size: total_disk_space_dir(unit.dir()),
                        source: Source::Unit(unit),
                    });
                }
            }
        }
    }

    let (remove, keep) = select_oldest(candidates, size_to_remove);

    if let Some(oldest_kept) = keep.first() {
        // TODO: consider formatting better for printing
        info!("Removing older than: {:?}", oldest_kept.last_used);
    }

    for candidate in keep {
        if let Source::Legacy {
            fingerprint_dir,
            hash,
        } = candidate.source
        {
            keep_legacy.entry(fingerprint_dir).or_default().insert(hash);
        }
    }

    let mut total_disk_space = 0;

    for (fingerprint_dir, keep) in keep_legacy {
        total_disk_space +=
            remove_not_built_with_in_a_profile(fingerprint_dir.parent().unwrap(), &keep, dry_run)?;
    }
    for candidate in remove {
        if let Source::Unit(unit) = candidate.source {
            total_disk_space += remove_unit(&unit, dry_run);
        }
    }

    Ok(total_disk_space)
}

#[cfg(test)]
mod tests {
    use super::{is_custom_toolchain, select_oldest, Candidate, Source};
    use crate::layout::BuildUnit;
    use pretty_assertions::assert_eq;
    use std::time::Duration;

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
    fn test_custom_toolchain() {
        #[rustfmt::skip]
        let custom_toolchains = [
            "1", "1.", "1.x", "1.x.x", "stablex", "stage1", "r2-stage1", "e9b1f9380fec42aa93b6998a1e1a1dc2ae9adaff",
        ];
        for toolchain in custom_toolchains {
            assert!(is_custom_toolchain(toolchain), "{}", toolchain);
        }

        #[rustfmt::skip]
        let standard_toolchains = [
            "stable", "beta", "nightly", "stable-x86_64-unknown-linux-gnu",
            "beta-2022-05-20-x86_64-unknown-linux-gnu", "1.22-x86_64-unknown-linux-gnu",
            "1.22", "1.22.0", "1.0.0",
        ];
        for toolchain in standard_toolchains {
            assert!(!is_custom_toolchain(toolchain), "{}", toolchain);
        }
    }
}
