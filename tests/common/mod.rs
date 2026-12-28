//! A project with a dependency and a build script, and ways to look at and age what cargo
//! built for it.

// Every test binary uses a different part of this.
#![allow(dead_code)]

use std::{
    collections::BTreeMap,
    env,
    fs::{self, File, FileTimes},
    path::{Path, PathBuf},
    process::Output,
    time::{Duration, SystemTime},
};

use assert_cmd::{cargo::cargo_bin, Command};
use pretty_assertions::assert_eq;
use tempfile::TempDir;
use walkdir::WalkDir;

pub const DAY: Duration = Duration::from_secs(24 * 3600);

/// Makes cargo >= 1.100 produce the legacy layout. Older versions ignore it.
pub const LEGACY_LAYOUT_ENV: &str = "__CARGO_TEMPORARY_BUILD_DIR_NEW_LAYOUT_OPT_OUT";

/// Makes cargo < 1.100 produce the layout with a dir per unit, which is unstable there.
pub const UNIT_LAYOUT_ENVS: [(&str, &str); 2] = [
    ("RUSTC_BOOTSTRAP", "1"),
    ("CARGO_UNSTABLE_BUILD_DIR_NEW_LAYOUT", "true"),
];

/// `rustc` hash of a toolchain that can't be installed.
pub const UNKNOWN_RUSTC: u64 = 42;

#[derive(Debug, Clone, Copy, PartialEq)]
pub enum Layout {
    Legacy,
    Unit,
}

#[derive(Debug, Clone, PartialEq)]
pub struct Unit {
    pub layout: Layout,
    pub fingerprint_dir: PathBuf,
}

pub struct Project {
    pub dir: TempDir,
}

impl Project {
    pub fn new() -> Self {
        Self::new_in(&env::temp_dir())
    }

    pub fn new_in(parent: &Path) -> Self {
        let project = Self {
            // Without the leading dot of the default prefix, which `--recursive` ignores.
            dir: tempfile::Builder::new()
                .prefix("project")
                .tempdir_in(parent)
                .unwrap(),
        };
        let write = |path: &str, contents: &str| project.write(path, contents);
        write(
            "Cargo.toml",
            r#"
            [package]
            name = "app"
            version = "0.1.0"
            edition = "2021"

            [dependencies]
            dep = { path = "dep" }

            [workspace]
            "#,
        );
        // OUT_DIR gets content that looks like cargo's own bookkeeping, because sweeping any
        // of it would break the build script's unit.
        write(
            "build.rs",
            r#"
            use std::{env, fs, path::Path};

            fn main() {
                println!("cargo:rerun-if-changed=build.rs");
                let out = env::var("OUT_DIR").unwrap();
                let out = Path::new(&out);
                fs::write(out.join("generated.rs"), "const GENERATED: u8 = 1;").unwrap();
                fs::create_dir_all(out.join("fingerprint")).unwrap();
                fs::write(out.join("fingerprint/decoy"), "").unwrap();
            }
            "#,
        );
        write(
            "src/main.rs",
            r#"
            include!(concat!(env!("OUT_DIR"), "/generated.rs"));

            fn main() {
                println!("{}", GENERATED + dep::one());
            }
            "#,
        );
        write(
            "dep/Cargo.toml",
            r#"
            [package]
            name = "dep"
            version = "0.1.0"
            edition = "2021"
            "#,
        );
        write("dep/src/lib.rs", "pub fn one() -> u8 { 1 }");
        project
    }

    pub fn write(&self, path: &str, contents: &str) {
        let path = self.dir.path().join(path);
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(path, contents).unwrap();
    }

    pub fn built() -> Self {
        let project = Self::new();
        project.build(&[]);
        project
    }

    pub fn target(&self) -> PathBuf {
        self.dir.path().join("target")
    }

    pub fn command(&self, cmd: Command, envs: &[(&str, &str)]) -> Output {
        let output = self.output(cmd, envs);
        assert!(output.status.success());
        output
    }

    /// Like [`Project::command`], for commands that may fail.
    pub fn output(&self, mut cmd: Command, envs: &[(&str, &str)]) -> Output {
        let output = cmd
            .current_dir(self.dir.path())
            // The user running the tests may have set these.
            .env_remove("CARGO_TARGET_DIR")
            .env_remove("CARGO_BUILD_BUILD_DIR")
            .envs(envs.iter().copied())
            .output()
            .unwrap();
        print!("{}", String::from_utf8_lossy(&output.stdout));
        print!("{}", String::from_utf8_lossy(&output.stderr));
        output
    }

    /// Builds and returns the names of the packages that had to be compiled.
    pub fn build(&self, envs: &[(&str, &str)]) -> Vec<String> {
        let mut cmd = Command::new(env!("CARGO"));
        cmd.arg("build");
        let mut compiled: Vec<_> = String::from_utf8(self.command(cmd, envs).stderr)
            .unwrap()
            .lines()
            .filter_map(|line| line.trim().strip_prefix("Compiling "))
            .map(|line| line.split(' ').next().unwrap().to_owned())
            .collect();
        compiled.sort();
        compiled
    }

    pub fn vacuum(&self, args: &[&str], envs: &[(&str, &str)]) -> String {
        let mut cmd = Command::new(cargo_bin("cargo-vacuum"));
        cmd.args(["vacuum", "--verbose"]).args(args);
        String::from_utf8(self.command(cmd, envs).stdout).unwrap()
    }

    /// Checks that a dry run announces something but leaves every file alone, then sweeps.
    pub fn dry_run_then_vacuum(&self, args: &[&str]) {
        let before = files(self.dir.path());
        let output = self.vacuum(&[args, &["--dry-run"]].concat(), &[]);
        assert!(output.contains("Would remove:"));
        assert!(!output.contains("Successfully removed:"));
        assert_eq!(files(self.dir.path()), before);

        let output = self.vacuum(args, &[]);
        assert!(output.contains("Successfully removed:"));
    }

    pub fn units_of(&self, package: &str) -> Vec<Unit> {
        units(&self.target()).remove(package).unwrap_or_default()
    }
}

pub fn files(dir: &Path) -> Vec<PathBuf> {
    let mut files: Vec<_> = WalkDir::new(dir)
        .into_iter()
        .map(|entry| entry.unwrap().into_path())
        .collect();
    files.sort();
    files
}

/// All the build units in a build dir, by package name.
pub fn units(build_dir: &Path) -> BTreeMap<String, Vec<Unit>> {
    let name = |path: &Path| path.file_name().unwrap().to_str().unwrap().to_owned();
    let mut units: BTreeMap<String, Vec<Unit>> = BTreeMap::new();
    for fingerprint_dir in files(build_dir) {
        let parent = fingerprint_dir.parent().unwrap();
        let (package, layout) = if name(parent) == ".fingerprint" {
            let unit_name = name(&fingerprint_dir);
            let (package, _hash) = unit_name.rsplit_once('-').unwrap();
            (package.to_owned(), Layout::Legacy)
        } else if name(&fingerprint_dir) == "fingerprint" && name(parent) != "out" {
            (name(parent.parent().unwrap()), Layout::Unit)
        } else {
            continue;
        };
        units.entry(package).or_default().push(Unit {
            layout,
            fingerprint_dir,
        });
    }
    units
}

impl Unit {
    pub fn last_used(&self, ago: Duration) {
        self.set_times(FileTimes::new().set_accessed(SystemTime::now() - ago));
    }

    /// Also ages the modification time. With `relatime`, reading a file only updates its access
    /// time if that is older than the modification time or than a day.
    pub fn built_and_last_used(&self, ago: Duration) {
        let time = SystemTime::now() - ago;
        self.set_times(FileTimes::new().set_accessed(time).set_modified(time));
    }

    fn set_times(&self, times: FileTimes) {
        for entry in fs::read_dir(&self.fingerprint_dir).unwrap() {
            let file = File::options()
                .write(true)
                .open(entry.unwrap().path())
                .unwrap();
            file.set_times(times).unwrap();
        }
    }

    /// Running a build script is a unit too, but not one that depends on the toolchain.
    pub fn has_toolchain(&self) -> bool {
        fs::read_dir(&self.fingerprint_dir)
            .unwrap()
            .map(|entry| entry.unwrap().path())
            .filter(|path| path.extension().is_some_and(|ext| ext == "json"))
            .any(|path| !fs::read_to_string(path).unwrap().contains("\"rustc\":0,"))
    }

    /// Makes the unit look like it was built by a toolchain that is no longer installed.
    pub fn built_by_unknown_toolchain(&self) {
        let json = fs::read_dir(&self.fingerprint_dir)
            .unwrap()
            .map(|entry| entry.unwrap().path())
            .find(|path| path.extension().is_some_and(|ext| ext == "json"))
            .unwrap();
        let contents = fs::read_to_string(&json).unwrap();
        let rustc = regex::Regex::new(r#""rustc":\d+"#).unwrap();
        assert!(rustc.is_match(&contents));
        let contents = rustc.replace(&contents, format!(r#""rustc":{UNKNOWN_RUSTC}"#));
        fs::write(json, contents.as_ref()).unwrap();
    }
}
