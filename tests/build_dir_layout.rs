//! End-to-end checks of what each criterion keeps and removes, on a project with a
//! dependency and a build script.
//!
//! Nothing here assumes which build-dir layout the `cargo` running the tests produces, so
//! running the suite with a cargo older than 1.100 covers the legacy layout.

mod common;

use std::{
    collections::BTreeMap,
    fs::{self, File, FileTimes},
    time::SystemTime,
};

use common::{files, units, Layout, Project, DAY, LEGACY_LAYOUT_ENV, UNIT_LAYOUT_ENVS};
use fs_extra::dir::get_size;
use pretty_assertions::assert_eq;
use tempfile::tempdir;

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

/// In the legacy layout, a name with a hash at the end stands for one unit. Packages and
/// binaries can have such a name as well.
#[test]
fn package_name_that_ends_like_a_hash() {
    for (args, remove_legacy) in [
        (["--time", "7"].as_slice(), true),
        (&["--installed"], true),
        (&["--time", "30"], false),
    ] {
        let project = Project::new();
        let [app, dep] = ["app-fedcba9876543210", "dep-0123456789abcdef"];
        for path in ["Cargo.toml", "dep/Cargo.toml"] {
            let manifest = fs::read_to_string(project.dir.path().join(path)).unwrap();
            let manifest = manifest
                .replace("name = \"app\"", &format!("name = \"{app}\""))
                .replace("name = \"dep\"", &format!("name = \"{dep}\""))
                .replace(
                    "path = \"dep\"",
                    &format!("path = \"dep\", package = \"{dep}\""),
                );
            project.write(path, &manifest);
        }
        project.build(&[(LEGACY_LAYOUT_ENV, "1")]);
        for package in [app, dep] {
            for unit in project.units_of(package) {
                assert_eq!(unit.layout, Layout::Legacy);
                if unit.has_toolchain() {
                    unit.built_by_unknown_toolchain();
                }
                // Last, because looking at the files updates the access time.
                unit.last_used(10 * DAY);
            }
        }
        project.build(&UNIT_LAYOUT_ENVS);
        let units = |layout| {
            let mut units = [project.units_of(app), project.units_of(dep)].concat();
            units.retain(|unit| unit.layout == layout);
            units
        };
        let new = units(Layout::Unit);
        assert!(new.len() > 2);
        assert_ne!(units(Layout::Legacy), []);
        let binary = project
            .target()
            .join("debug")
            .join(format!("{app}{}", std::env::consts::EXE_SUFFIX));
        assert!(binary.exists());

        if remove_legacy {
            project.dry_run_then_vacuum(args);
            assert!(units(Layout::Legacy).len() < 2);
        } else {
            project.vacuum(args, &[]);
        }

        assert_eq!(units(Layout::Unit), new);
        assert!(binary.exists());
        assert!(project.build(&UNIT_LAYOUT_ENVS).is_empty());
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
    use std::{fs, os::unix::fs::PermissionsExt};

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
