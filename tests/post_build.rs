//! What makes `cargo vacuum` usable as an automatic step after every build: rules from the
//! manifest, sweeps that don't disturb each other or a running build, and the `run` wrapper.

mod common;

use std::{
    env,
    fs::{self, File},
    path::{Path, PathBuf},
    process::{Output, Stdio},
    thread::sleep,
    time::{Duration, Instant},
};

use assert_cmd::{cargo::cargo_bin, Command};
use common::{files, units, Project, DAY};
use fs_extra::dir::get_size;
use pretty_assertions::assert_eq;
use tempfile::tempdir;

impl Project {
    fn configure(&self, rules: &str) {
        self.append_manifest(&format!("[workspace.metadata.vacuum]\n{rules}\n"));
    }

    fn append_manifest(&self, toml: &str) {
        let manifest = fs::read_to_string(self.dir.path().join("Cargo.toml")).unwrap();
        self.write("Cargo.toml", &format!("{manifest}\n{toml}"));
    }

    fn try_vacuum(&self, args: &[&str]) -> Output {
        let mut cmd = Command::new(cargo_bin("cargo-vacuum"));
        cmd.arg("vacuum").args(args);
        self.output(cmd, &[])
    }

    fn cargo(&self, args: &[&str]) {
        let mut cmd = Command::new(env!("CARGO"));
        cmd.args(args);
        self.command(cmd, &[]);
    }

    fn age(&self, package: &str) {
        for unit in self.units_of(package) {
            unit.built_and_last_used(10 * DAY);
        }
    }
}

fn stdout(output: &Output) -> &str {
    std::str::from_utf8(&output.stdout).unwrap()
}

fn stderr(output: &Output) -> &str {
    std::str::from_utf8(&output.stderr).unwrap()
}

/// The rest of every line that contains `marker`, sorted.
fn after<'a>(marker: &str, output: &'a str) -> Vec<&'a str> {
    let mut found: Vec<_> = output
        .lines()
        .filter_map(|line| line.split_once(marker))
        .map(|(_, rest)| rest)
        .collect();
    found.sort_unstable();
    found
}

/// Checks that a dry run announces exactly what the sweep then does, and returns the paths.
fn dry_run_matches_vacuum(project: &Project) -> Vec<String> {
    let before = files(project.dir.path());
    let dry_run = project.vacuum(&["--dry-run"], &[]);
    assert_eq!(files(project.dir.path()), before);
    let vacuum = project.vacuum(&[], &[]);

    let removed = after("Successfully removed: ", &vacuum);
    assert_eq!(after("Would remove: ", &dry_run), removed);
    assert_eq!(
        after("Would clean: ", &dry_run),
        after("Cleaned: ", &vacuum)
    );
    removed.into_iter().map(ToOwned::to_owned).collect()
}

mod config {
    use super::*;
    use pretty_assertions::assert_eq;

    #[test]
    fn some_rule_is_required() {
        let project = Project::built();
        let before = files(&project.target());

        for args in [[].as_slice(), &["--recursive", "."]] {
            let output = project.try_vacuum(args);
            assert!(!output.status.success());
            assert!(stderr(&output).contains("--time"));
            assert!(stderr(&output).contains("[workspace.metadata.vacuum]"));
        }
        assert_eq!(files(&project.target()), before);
    }

    #[test]
    fn rule_is_read_from_the_workspace() {
        let project = Project::built();
        project.configure("time = 7");
        let app = project.units_of("app");
        project.age("dep");

        dry_run_matches_vacuum(&project);

        assert_eq!(project.units_of("dep"), []);
        assert_eq!(project.units_of("app"), app);
    }

    #[test]
    fn rule_is_read_from_the_package_without_a_workspace() {
        let project = Project::new();
        let manifest = fs::read_to_string(project.dir.path().join("Cargo.toml")).unwrap();
        project.write("Cargo.toml", &manifest.replace("[workspace]", ""));
        project.append_manifest("[package.metadata.vacuum]\ntime = 0");
        project.build(&[]);

        project.vacuum(&[], &[]);

        assert!(units(&project.target()).is_empty());
    }

    #[test]
    fn flags_replace_the_config() {
        let project = Project::built();
        project.configure("time = 0");
        let before = files(&project.target());

        project.vacuum(&["--maxsize", "1GB"], &[]);

        assert_eq!(files(&project.target()), before);
    }

    #[test]
    fn all_rules_are_applied() {
        let project = Project::built();
        project.configure("installed = true\ntime = 7");
        project.age("dep");
        for unit in project.units_of("app") {
            unit.built_by_unknown_toolchain();
        }
        let size = get_size(project.target()).unwrap();

        let removed = dry_run_matches_vacuum(&project);

        assert!(removed.iter().any(|path| path.contains("dep")));
        assert!(removed.iter().any(|path| path.contains("app")));
        // The compiled build script of `app` can have a fingerprint without a rustc hash.
        assert_eq!(project.units_of("dep"), []);
        assert!(get_size(project.target()).unwrap() < size);
    }

    /// What `time` removes counts towards `maxsize`, also when nothing is removed for real.
    #[test]
    fn maxsize_is_applied_to_what_the_other_rules_leave() {
        let project = Project::built();
        project.age("dep");
        let app = project.units_of("app");
        let size = get_size(project.target()).unwrap();
        project.configure(&format!("maxsize = \"{}B\"\ntime = 7", size - 1));

        let removed = dry_run_matches_vacuum(&project);

        assert!(!removed.is_empty());
        assert_eq!(project.units_of("dep"), []);
        assert_eq!(project.units_of("app"), app);
    }

    #[test]
    fn maxsize_is_applied_after_the_other_rules() {
        let project = Project::built();
        project.age("dep");
        // An integer is in MB, like for the flag.
        project.configure("maxsize = 0\ntime = 7");

        dry_run_matches_vacuum(&project);

        assert!(units(&project.target()).is_empty());
    }

    #[test]
    fn invalid_config_is_an_error() {
        let cases = [
            ("time = 7\ntiem = 7", "tiem"),
            ("time = \"7\"", "time"),
            ("time = -1", "time"),
            ("installed = 1", "installed"),
            ("maxsize = \"lots\"", "maxsize"),
            ("maxsize = true", "maxsize"),
            ("", "no rule"),
            ("installed = false", "no rule"),
        ];
        for (rules, message) in cases {
            let project = Project::new();
            project.configure(rules);
            fs::create_dir_all(project.target()).unwrap();

            let output = project.try_vacuum(&[]);

            assert!(!output.status.success(), "{rules}");
            assert!(stderr(&output).contains("metadata.vacuum"), "{rules}");
            assert!(stderr(&output).contains(message), "{rules}");
        }
    }

    #[test]
    fn every_project_uses_its_own() {
        let root = tempdir().unwrap();
        let [all, old, none] = [(); 3].map(|()| {
            let project = Project::new_in(root.path());
            project.build(&[]);
            project
        });
        all.configure("time = 0");
        old.configure("time = 7");
        let before = [&old, &none].map(|project| files(&project.target()));
        let path = |project: &Project| project.dir.path().to_str().unwrap().to_owned();

        // Named explicitly, so leaving one out silently would be wrong.
        let output = old.try_vacuum(&[&path(&all), &path(&none)]);
        assert!(!output.status.success());
        assert!(stderr(&output).contains(&path(&none)));
        assert!(!units(&all.target()).is_empty());

        old.vacuum(&["--recursive", root.path().to_str().unwrap()], &[]);

        assert!(units(&all.target()).is_empty());
        assert_eq!(
            [&old, &none].map(|project| files(&project.target())),
            before
        );
    }
}

/// `--installed` has to read the fingerprints, and access times are what `--time` goes by.
#[test]
fn reading_fingerprints_is_not_a_use() {
    for args in [["--installed"].as_slice(), &["--installed", "--dry-run"]] {
        let project = Project::built();
        project.age("dep");

        project.vacuum(args, &[]);
        assert_ne!(project.units_of("dep"), []);
        project.vacuum(&["--time", "7"], &[]);

        assert_eq!(project.units_of("dep"), []);
        assert_ne!(project.units_of("app"), []);
    }
}

mod lock {
    use super::*;
    use pretty_assertions::assert_eq;

    const SKIPPED: &str = "build in progress, skipped";

    fn lock_files(project: &Project) -> Vec<PathBuf> {
        files(&project.target())
            .into_iter()
            .filter(|path| path.is_file())
            .filter(|path| {
                let name = path.file_name().unwrap().to_str().unwrap();
                name.starts_with(".cargo-") && name.ends_with("lock")
            })
            .collect()
    }

    #[test]
    fn profile_in_use_is_skipped() {
        // `.cargo-build-lock` only exists since cargo 1.96, which takes a shared lock on
        // `.cargo-lock`. Before, that was the only one.
        for name in [".cargo-lock", ".cargo-build-lock"] {
            for lock in [File::try_lock, File::try_lock_shared] {
                let project = Project::built();
                project.cargo(&["build", "--release"]);
                let debug = files(&project.target().join("debug"));
                // Like cargo does it. Windows can't lock a file that is only open for appending.
                let held = File::options()
                    .read(true)
                    .write(true)
                    .create(true)
                    .truncate(false)
                    .open(project.target().join("debug").join(name))
                    .unwrap();
                lock(&held).unwrap();
                let debug_units = units(&project.target().join("debug"));

                let dry_run = project.vacuum(&["--all", "--dry-run"], &[]);
                assert!(!dry_run.contains(SKIPPED));
                assert!(dry_run.contains("debug"));

                for args in [["--all"].as_slice(), &["--maxsize", "0"]] {
                    let output = project.vacuum(args, &[]);
                    assert!(output.contains(SKIPPED));
                    assert_eq!(units(&project.target().join("debug")), debug_units);
                    assert!(files(&project.target().join("debug")).len() >= debug.len());
                }
                assert!(units(&project.target().join("release")).is_empty());

                // Windows may take a while to release the lock if the file is just closed.
                held.unlock().unwrap();
                assert!(!project.vacuum(&["--all"], &[]).contains(SKIPPED));
                assert!(units(&project.target()).is_empty());
            }
        }
    }

    #[test]
    fn lock_files_are_not_created() {
        let project = Project::built();
        for path in lock_files(&project) {
            fs::remove_file(path).unwrap();
        }

        project.vacuum(&["--all"], &[]);

        assert!(units(&project.target()).is_empty());
        assert_eq!(lock_files(&project), Vec::<PathBuf>::new());
    }

    #[test]
    fn running_build_is_not_disturbed() {
        let project = Project::built();
        project.write(
            "build.rs",
            r#"
            fn main() {
                let out = std::env::var("OUT_DIR").unwrap();
                std::fs::write(out + "/generated.rs", "const GENERATED: u8 = 1;").unwrap();
                std::fs::write("started", "").unwrap();
                while !std::path::Path::new("continue").exists() {
                    std::thread::sleep(std::time::Duration::from_millis(10));
                }
            }
            "#,
        );
        let mut build = std::process::Command::new(env!("CARGO"))
            .arg("build")
            .current_dir(project.dir.path())
            .env_remove("CARGO_TARGET_DIR")
            .env_remove("CARGO_BUILD_BUILD_DIR")
            .stderr(Stdio::null())
            .spawn()
            .unwrap();
        let start = Instant::now();
        while !project.dir.path().join("started").exists() {
            assert!(start.elapsed() < Duration::from_secs(60));
            sleep(Duration::from_millis(10));
        }
        let before = units(&project.target());

        let output = project.try_vacuum(&["--all"]);
        let after = units(&project.target());
        project.write("continue", "");

        assert!(build.wait().unwrap().success());
        assert!(output.status.success());
        assert!(stdout(&output).contains(SKIPPED));
        assert_eq!(after, before);
    }
}

mod run {
    use super::*;
    use pretty_assertions::assert_eq;

    #[test]
    fn sweeps_after_the_command() {
        let project = Project::new();
        project.configure("time = 0");

        let output = project.try_vacuum(&["run", "--", "build", "--message-format=json"]);

        assert!(output.status.success());
        assert!(units(&project.target()).is_empty());
        assert!(stderr(&output).contains("Cleaned: "));
        // Nothing but the output of the command
        assert!(stdout(&output).contains("build-finished"));
        for line in stdout(&output).lines() {
            assert!(line.starts_with('{'), "{line}");
        }
    }

    #[test]
    fn flags_replace_the_config() {
        let project = Project::new();
        project.configure("time = 0");

        let output = project.try_vacuum(&["--time", "7", "run", "--", "build"]);
        assert!(output.status.success());
        assert!(!units(&project.target()).is_empty());

        let output = project.try_vacuum(&["--dry-run", "run", "--", "build"]);
        assert!(output.status.success());
        assert!(stderr(&output).contains("Would clean: "));
        assert!(!units(&project.target()).is_empty());
    }

    #[test]
    fn exit_code_is_that_of_the_command() {
        let project = Project::built();
        project.configure("time = 0");
        project.write("src/main.rs", "fn main() { std::process::exit(42) }");

        let output = project.try_vacuum(&["run", "--", "run"]);
        assert_eq!(output.status.code(), Some(42));
        assert!(units(&project.target()).is_empty());

        project.write("src/main.rs", "fn main() { does not compile }");
        let output = project.try_vacuum(&["run", "--", "build"]);
        assert_eq!(output.status.code(), Some(101));
        assert!(stderr(&output).contains("Cleaned: "));
        assert!(units(&project.target()).is_empty());
    }

    #[test]
    fn failure_to_sweep_is_a_warning() {
        for (rules, message) in [
            (None, "[workspace.metadata.vacuum]"),
            (Some("tiem = 7"), "tiem"),
        ] {
            let project = Project::new();
            if let Some(rules) = rules {
                project.configure(rules);
            }

            let output = project.try_vacuum(&["run", "--", "build"]);

            assert!(output.status.success());
            assert!(stderr(&output).contains("[WARN]"));
            assert!(stderr(&output).contains(message));
        }
    }

    #[test]
    fn options_that_make_no_sense_are_rejected() {
        let project = Project::new();
        project.configure("time = 0");
        for args in [
            ["--stamp"].as_slice(),
            &["--recursive"],
            &["--hidden"],
            &["."],
        ] {
            let output = project.try_vacuum(&[args, &["run", "--", "build"]].concat());
            assert_eq!(output.status.code(), Some(2), "{args:?}");
        }
        assert!(!project.target().exists());
    }

    #[test]
    fn dir_named_run_can_still_be_swept() {
        let project = Project::built();
        project.write("run/Cargo.toml", "[package]\nname = \"run\"\n[workspace]");
        project.write("run/src/lib.rs", "");
        project.cargo(&["build", "--manifest-path", "run/Cargo.toml"]);
        let target = project.dir.path().join("run/target");
        assert!(!units(&target).is_empty());

        project.vacuum(&["--all", "./run"], &[]);

        assert!(units(&target).is_empty());
        assert!(!units(&project.target()).is_empty());
    }

    /// The documented integration, including from below the root and with more arguments.
    #[test]
    fn works_as_an_alias() {
        let project = Project::new();
        project.configure("time = 0");
        project.write(
            ".cargo/config.toml",
            "[alias]\nb = \"vacuum run -- build\"\nr = \"vacuum run -- run\"",
        );
        project.write(
            "src/main.rs",
            "fn main() { println!(\"{:?}\", std::env::args().skip(1).collect::<Vec<_>>()) }",
        );
        let cargo_home = tempdir().unwrap();
        let bin = cargo_bin("cargo-vacuum");
        let path = env::join_paths(
            [bin.parent().unwrap().to_owned()]
                .into_iter()
                .chain(env::split_paths(&env::var_os("PATH").unwrap())),
        )
        .unwrap();
        let cargo = |dir: &Path, args: &[&str]| {
            Command::new(env!("CARGO"))
                .args(args)
                .current_dir(dir)
                .env("PATH", &path)
                // Cargo prefers subcommands that are installed there.
                .env("CARGO_HOME", cargo_home.path())
                .env_remove("CARGO_TARGET_DIR")
                .env_remove("CARGO_BUILD_BUILD_DIR")
                .output()
                .unwrap()
        };

        let output = cargo(project.dir.path(), &["b", "--release"]);
        assert!(output.status.success(), "{}", stderr(&output));
        assert!(stderr(&output).contains("Finished `release`"));
        assert!(stderr(&output).contains("Cleaned: "));
        assert!(project.target().join("release").exists());
        assert!(units(&project.target()).is_empty());

        let output = cargo(&project.dir.path().join("src"), &["r", "--", "--flag"]);
        assert!(output.status.success(), "{}", stderr(&output));
        assert_eq!(stdout(&output).trim(), "[\"--flag\"]");
        assert!(units(&project.target()).is_empty());

        project.write("src/main.rs", "fn main() { does not compile }");
        let output = cargo(project.dir.path(), &["b"]);
        assert_eq!(output.status.code(), Some(101));
        assert!(stderr(&output).contains("Cleaned: "));
    }
}
