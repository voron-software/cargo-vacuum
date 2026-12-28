//! End-to-end checks of what each criterion keeps and removes, on a project with a
//! dependency and a build script.
//!
//! Nothing here assumes which build-dir layout the `cargo` running the tests produces, so
//! running the suite with a cargo older than 1.100 covers the legacy layout.

use std::{
    collections::BTreeMap,
    fs::{self, File, FileTimes},
    path::{Path, PathBuf},
    process::Output,
    time::{Duration, SystemTime},
};

use assert_cmd::{cargo::cargo_bin, Command};
use fs_extra::dir::get_size;
use pretty_assertions::assert_eq;
use tempfile::{tempdir, TempDir};
use walkdir::WalkDir;

const DAY: Duration = Duration::from_secs(24 * 3600);

/// Makes cargo >= 1.100 produce the legacy layout. Older versions ignore it.
const LEGACY_LAYOUT_ENV: &str = "__CARGO_TEMPORARY_BUILD_DIR_NEW_LAYOUT_OPT_OUT";

/// `rustc` hash of a toolchain that can't be installed.
const UNKNOWN_RUSTC: u64 = 42;

#[derive(Debug, Clone, Copy, PartialEq)]
enum Layout {
    Legacy,
    Unit,
}

#[derive(Debug, Clone, PartialEq)]
struct Unit {
    layout: Layout,
    fingerprint_dir: PathBuf,
}

struct Project {
    dir: TempDir,
}

impl Project {
    fn new() -> Self {
        let dir = tempdir().unwrap();
        let write = |path: &str, contents: &str| {
            let path = dir.path().join(path);
            fs::create_dir_all(path.parent().unwrap()).unwrap();
            fs::write(path, contents).unwrap();
        };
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
        Self { dir }
    }

    fn built() -> Self {
        let project = Self::new();
        project.build(&[]);
        project
    }

    fn target(&self) -> PathBuf {
        self.dir.path().join("target")
    }

    fn command(&self, mut cmd: Command, envs: &[(&str, &str)]) -> Output {
        let output = cmd
            .current_dir(self.dir.path())
            // The user running the tests may have set these.
            .env_remove("CARGO_TARGET_DIR")
            .env_remove("CARGO_BUILD_BUILD_DIR")
            .envs(envs.iter().copied())
            .assert()
            .success()
            .get_output()
            .clone();
        print!("{}", String::from_utf8_lossy(&output.stdout));
        print!("{}", String::from_utf8_lossy(&output.stderr));
        output
    }

    /// Builds and returns the names of the packages that had to be compiled.
    fn build(&self, envs: &[(&str, &str)]) -> Vec<String> {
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

    fn vacuum(&self, args: &[&str], envs: &[(&str, &str)]) -> String {
        let mut cmd = Command::new(cargo_bin("cargo-vacuum"));
        cmd.args(["vacuum", "--verbose"]).args(args);
        String::from_utf8(self.command(cmd, envs).stdout).unwrap()
    }

    /// Checks that a dry run announces something but leaves every file alone, then sweeps.
    fn dry_run_then_vacuum(&self, args: &[&str]) {
        let before = files(self.dir.path());
        let output = self.vacuum(&[args, &["--dry-run"]].concat(), &[]);
        assert!(output.contains("Would remove:"));
        assert!(!output.contains("Successfully removed:"));
        assert_eq!(files(self.dir.path()), before);

        let output = self.vacuum(args, &[]);
        assert!(output.contains("Successfully removed:"));
    }

    fn units_of(&self, package: &str) -> Vec<Unit> {
        units(&self.target()).remove(package).unwrap_or_default()
    }
}

fn files(dir: &Path) -> Vec<PathBuf> {
    let mut files: Vec<_> = WalkDir::new(dir)
        .into_iter()
        .map(|entry| entry.unwrap().into_path())
        .collect();
    files.sort();
    files
}

/// All the build units in a build dir, by package name.
fn units(build_dir: &Path) -> BTreeMap<String, Vec<Unit>> {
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
    fn last_used(&self, ago: Duration) {
        let times = FileTimes::new().set_accessed(SystemTime::now() - ago);
        for entry in fs::read_dir(&self.fingerprint_dir).unwrap() {
            let file = File::options()
                .write(true)
                .open(entry.unwrap().path())
                .unwrap();
            file.set_times(times).unwrap();
        }
    }

    /// Makes the unit look like it was built by a toolchain that is no longer installed.
    fn built_by_unknown_toolchain(&self) {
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

#[test]
fn time_keeps_everything_that_was_used_recently() {
    let project = Project::built();
    let before = files(&project.target());

    for args in [["--time", "7"].as_slice(), &["--time", "7", "--dry-run"]] {
        let output = project.vacuum(args, &[]);
        assert!(!output.contains("Successfully removed:"));
        assert!(!output.contains("Would remove:"));
        assert_eq!(files(&project.target()), before);
    }
    assert!(project.build(&[]).is_empty());
}

#[test]
fn time_removes_only_what_was_not_used_recently() {
    let project = Project::built();
    let app = project.units_of("app");
    for unit in project.units_of("dep") {
        unit.last_used(10 * DAY);
    }

    project.dry_run_then_vacuum(&["--time", "7"]);

    assert_eq!(project.units_of("dep"), []);
    assert_eq!(project.units_of("app"), app);
    assert!(project.build(&[]).contains(&"dep".to_owned()));
}

/// The build script's outputs are only valid as a whole, whatever their names and age.
#[test]
fn out_dir_is_not_swept_on_its_own() {
    let project = Project::built();
    let decoy = files(&project.target())
        .into_iter()
        .find(|path| path.ends_with("out/fingerprint/decoy"))
        .unwrap();
    let old = FileTimes::new().set_accessed(SystemTime::now() - 10 * DAY);
    File::options()
        .write(true)
        .open(&decoy)
        .unwrap()
        .set_times(old)
        .unwrap();

    project.vacuum(&["--time", "7"], &[]);

    assert!(decoy.exists());
}

#[test]
fn maxsize_removes_the_oldest_first() {
    let project = Project::built();
    let app = project.units_of("app");
    let [dep] = project.units_of("dep").try_into().unwrap();
    dep.last_used(10 * DAY);
    let size = get_size(project.target()).unwrap();
    // Legacy units are only removed when that leaves the target dir above the limit, so
    // leave some room next to the size of `dep`, which is a few KiB.
    let maxsize = match dep.layout {
        Layout::Unit => size - 1,
        Layout::Legacy => size - 20_000,
    };

    project.dry_run_then_vacuum(&["--maxsize", &format!("{maxsize}B")]);

    assert_eq!(project.units_of("dep"), []);
    if dep.layout == Layout::Unit {
        assert_eq!(project.units_of("app"), app);
        assert!(get_size(project.target()).unwrap() <= maxsize);
    }
}

#[test]
fn maxsize_removes_nothing_below_the_limit() {
    let project = Project::built();
    let before = files(&project.target());

    project.vacuum(&["--maxsize", "1GB"], &[]);

    assert_eq!(files(&project.target()), before);
}

#[test]
fn installed_removes_only_units_of_missing_toolchains() {
    let project = Project::built();
    let app = project.units_of("app");
    for unit in project.units_of("dep") {
        unit.built_by_unknown_toolchain();
    }

    project.dry_run_then_vacuum(&["--installed"]);

    assert_eq!(project.units_of("dep"), []);
    assert_eq!(project.units_of("app"), app);
}

#[test]
fn toolchains_removes_only_units_of_other_toolchains() {
    let Ok(active) = std::process::Command::new("rustup")
        .args(["show", "active-toolchain"])
        .output()
    else {
        eprintln!("skipped: --toolchains only works with rustup");
        return;
    };
    let active = String::from_utf8(active.stdout).unwrap();
    let active = active.split_whitespace().next().unwrap();

    let project = Project::built();
    let app = project.units_of("app");
    for unit in project.units_of("dep") {
        unit.built_by_unknown_toolchain();
    }

    project.dry_run_then_vacuum(&["--toolchains", active]);

    assert_eq!(project.units_of("dep"), []);
    assert_eq!(project.units_of("app"), app);
}

/// A target dir that was used both before and after upgrading to cargo 1.100.
#[test]
fn both_layouts_in_one_target_dir() {
    for args in [["--time", "7"].as_slice(), &["--maxsize", "0"]] {
        let project = Project::new();
        project.build(&[(LEGACY_LAYOUT_ENV, "1")]);
        project.build(&[]);
        for unit in units(&project.target()).values().flatten() {
            unit.last_used(10 * DAY);
        }

        project.dry_run_then_vacuum(args);

        assert_eq!(units(&project.target()), BTreeMap::new());
    }
}

#[test]
fn build_dir_outside_of_the_target_dir() {
    let project = Project::new();
    let build_dir = tempdir().unwrap();
    let envs = [("CARGO_BUILD_BUILD_DIR", build_dir.path().to_str().unwrap())];
    project.build(&envs);
    assert_ne!(units(build_dir.path()), BTreeMap::new());

    for args in [
        ["--time", "0"].as_slice(),
        &["--time", "0", "--recursive", "."],
    ] {
        project.build(&envs);
        let before = files(build_dir.path());
        project.vacuum(&[args, &["--dry-run"]].concat(), &envs);
        assert_eq!(files(build_dir.path()), before);

        project.vacuum(args, &envs);
        assert_eq!(units(build_dir.path()), BTreeMap::new());
        assert!(project.target().join("debug").exists());
    }
}

/// Only for the unit based layout: the legacy layout can't tell the files of such a unit
/// from the others in the profile, so there it stops the sweep of the target dir.
#[test]
#[cfg(unix)]
fn unreadable_unit_does_not_stop_the_sweep() {
    use std::os::unix::fs::PermissionsExt;

    let project = Project::built();
    let [dep] = project.units_of("dep").try_into().unwrap();
    if dep.layout == Layout::Legacy {
        return;
    }
    let set_mode = |mode| {
        let unit_dir = dep.fingerprint_dir.parent().unwrap();
        fs::set_permissions(unit_dir, fs::Permissions::from_mode(mode)).unwrap()
    };

    set_mode(0o000);
    let outputs = [["--time", "0"], ["--maxsize", "0"]].map(|args| project.vacuum(&args, &[]));
    // Before any assertion, because `TempDir` can't clean up an unreadable dir.
    set_mode(0o755);

    assert!(outputs.iter().all(|output| output.contains("[WARN]")));
    assert_eq!(project.units_of("app"), []);
    assert_eq!(project.units_of("dep"), [dep]);
}
