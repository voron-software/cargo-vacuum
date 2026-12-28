#![allow(deprecated)]
use anyhow::{bail, Context, Error};
use log::{debug, info, trace, warn};
use rustc_stable_hash::StableSipHasher128 as StableHasher;
use serde_derive::Deserialize;
use serde_json::from_str;
use std::{
    collections::HashSet,
    fs::{self, File, FileTimes},
    hash::{Hash, Hasher, SipHasher},
    io::{self, prelude::*},
    path::Path,
    process::Command,
    time::{Duration, SystemTime},
};

use crate::rules::Toolchains;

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
pub fn hash_from_path_name(filename: &str) -> Option<&str> {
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

/// The access time tells when cargo last used the artifact. If looking at it changed that, a
/// sweep by toolchain would make everything look recently used to the next sweep by age.
///
/// Restoring the time works on every OS. `O_NOATIME` would avoid the update in the first place,
/// but only on Linux, not on every filesystem, and only where restoring is permitted as well.
fn read_keeping_access_time(path: &Path) -> io::Result<String> {
    let mut file = File::options()
        .read(true)
        // Windows only lets handles with write access change the times.
        .write(cfg!(windows))
        .open(path)
        .or_else(|_| File::open(path))?;
    let accessed = file.metadata()?.accessed();

    let mut contents = String::new();
    file.read_to_string(&mut contents)?;

    // Most of the time there is nothing to do, because of mount options like `relatime`.
    if let (Ok(before), Ok(after)) = (accessed, file.metadata()?.accessed()) {
        if before != after {
            if let Err(e) = file.set_times(FileTimes::new().set_accessed(before)) {
                debug!("Failed to restore the access time: {path:?} {e}");
            }
        }
    }
    Ok(contents)
}

impl Fingerprint {
    /// Attempts to load the the Fingerprint data for a given fingerprint directory.
    fn load(fingerprint_dir: &Path) -> Result<Self, Error> {
        for entry in fs::read_dir(fingerprint_dir)? {
            let path = entry?.path();
            if let Some(ext) = path.extension() {
                if ext == "json" {
                    if let Ok(fing) = from_str(&read_keeping_access_time(&path)?) {
                        return Ok(fing);
                    }
                }
            }
        }
        bail!("did not fine a fingerprint file in {:?}", fingerprint_dir)
    }
}

pub fn load_all_fingerprints_built_with(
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
        if path.is_dir() && built_with_any_of(&path, installed_rustc) {
            let name = path.file_name().unwrap().to_string_lossy();
            if let Some(hash) = hash_from_path_name(&name) {
                keep.insert(hash.to_string());
            }
        }
    }
    trace!("Hashs to keep: {:#?}", keep);
    Ok(keep)
}

/// `now` has to be the same for everything that gets compared. Otherwise the time it takes to
/// look at the artifacts changes their order, and a dry run can differ from the actual run.
pub fn last_used_time(fingerprint_dir: &Path, now: SystemTime) -> Result<Duration, Error> {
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

pub fn load_all_fingerprints_by_time(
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

pub fn load_all_fingerprints_newer_than(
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

/// `true` if it can't be determined, as there are files that don't have the data we need.
pub fn built_with_any_of(fingerprint_dir: &Path, rustc_hashes: &HashSet<u64>) -> bool {
    Fingerprint::load(fingerprint_dir)
        .map(|f| rustc_hashes.contains(&f.rustc))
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

pub fn hash_toolchains(toolchains: &Toolchains) -> Result<HashSet<u64>, Error> {
    let hashed_versions = if let Toolchains::Named(versions) = toolchains {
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

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs::FileTimes;
    use tempfile::tempdir;

    #[test]
    fn test_read_keeping_access_time() {
        let dir = tempdir().unwrap();
        let path = dir.path().join("lib-foo.json");
        fs::write(&path, "{}").unwrap();
        // Older than a day, so that `relatime` does not hide the problem.
        let old = SystemTime::now() - Duration::from_secs(10 * 24 * 3600);
        File::options()
            .write(true)
            .open(&path)
            .unwrap()
            .set_times(FileTimes::new().set_accessed(old).set_modified(old))
            .unwrap();
        let times = || {
            let metadata = fs::metadata(&path).unwrap();
            (metadata.accessed().unwrap(), metadata.modified().unwrap())
        };
        let before = times();

        assert_eq!(read_keeping_access_time(&path).unwrap(), "{}");

        assert_eq!(times(), before);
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
