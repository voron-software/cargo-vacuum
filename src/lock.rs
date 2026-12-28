//! Cargo's lock on a profile dir, so that a sweep and a build don't get in each other's way.
//!
//! See `src/compiler/layout.rs` and `src/util/flock.rs` in the cargo repository. For every
//! `[<target>/]<profile>` it uses, cargo keeps these locked until it is done compiling:
//!
//! - Since 1.96, `.cargo-build-lock` in the build dir (exclusive, but shared with
//!   `-Zfine-grain-locking`) and `.cargo-lock` in the artifact dir (shared). There is also a
//!   `.cargo-artifact-lock`, but it is never held without `.cargo-lock`.
//! - Before, `.cargo-lock` in both dirs.
//!
//! An exclusive lock on both files therefore excludes every version, in either kind of dir.

use anyhow::{Context, Result};
use log::debug;
use std::{
    fs::{File, TryLockError},
    io::ErrorKind,
    path::Path,
};

const LOCK_FILES: [&str; 2] = [".cargo-build-lock", ".cargo-lock"];

/// Keeps cargo from using the profile dir until it is dropped.
#[derive(Debug)]
pub struct ProfileLock {
    files: Vec<File>,
}

impl Drop for ProfileLock {
    fn drop(&mut self) {
        for file in &self.files {
            // Closing the file is enough on Unix, but Windows may take a while to release the
            // lock then, and a waiting build or our next sweep should not notice.
            if let Err(e) = file.unlock() {
                debug!("Failed to unlock: {e}");
            }
        }
    }
}

#[derive(Debug)]
pub enum TryLock {
    Locked(ProfileLock),
    InUse,
}

/// Does not wait for the lock. Neither creates lock files: cargo leaves them out where locking
/// is unreliable, like on NFS, where even an attempt to lock can block forever.
pub fn try_lock_profile(profile_dir: &Path) -> Result<TryLock> {
    let mut lock = ProfileLock { files: vec![] };
    for name in LOCK_FILES {
        let path = profile_dir.join(name);
        // Reading is enough for an exclusive lock, on Windows too.
        let file = match File::open(&path) {
            Ok(file) => file,
            Err(e) if e.kind() == ErrorKind::NotFound => continue,
            Err(e) => {
                return Err(e).with_context(|| format!("failed to open \"{}\"", path.display()))
            }
        };
        // This is what cargo itself uses, so both see each other's locks on every OS.
        match file.try_lock() {
            Ok(()) => lock.files.push(file),
            Err(TryLockError::WouldBlock) => return Ok(TryLock::InUse),
            // Cargo goes on without a lock in this case, so there is nothing to respect.
            Err(TryLockError::Error(e)) if e.kind() == ErrorKind::Unsupported => {
                debug!("Locking is not supported: {path:?}");
            }
            Err(TryLockError::Error(e)) => {
                return Err(e).with_context(|| format!("failed to lock \"{}\"", path.display()))
            }
        }
    }
    Ok(TryLock::Locked(lock))
}
