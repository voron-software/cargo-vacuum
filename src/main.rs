use anyhow::{bail, Context};
use cargo_metadata::{Error, Metadata, MetadataCommand};
use crossterm::tty::IsTty;
use fern::colors::{Color, ColoredLevelConfig};

use log::{debug, info, log, warn, Level};
use std::{
    collections::{HashMap, HashSet},
    env,
    ffi::{OsStr, OsString},
    path::{Path, PathBuf},
    process::{Command, ExitStatus},
    time::Duration,
};
use walkdir::WalkDir;

mod cli;
mod fingerprint;
mod layout;
mod lock;
mod rules;
mod stamp;
mod sweep;
mod util;

use self::cli::{Action, Criterion, Invocation, Projects};
use self::fingerprint::hash_toolchains;
use self::rules::{Rule, Rules, Toolchains, PACKAGE_TABLE, WORKSPACE_TABLE};
use self::stamp::Timestamp;
use self::sweep::{sweep, Mode};
use self::util::{format_bytes, format_bytes_or_nothing};

#[derive(Clone, Copy)]
enum LogTo {
    Stdout,
    /// When stdout belongs to a wrapped command, whose output may get parsed
    Stderr,
}

/// Setup logging according to verbose flag.
fn setup_logging(verbosity_level: u8, log_to: LogTo) {
    let level = match verbosity_level {
        0 => log::LevelFilter::Info,
        1 => log::LevelFilter::Debug,
        2.. => log::LevelFilter::Trace,
    };

    let (isatty, output) = match log_to {
        LogTo::Stdout => (
            std::io::stdout().is_tty(),
            fern::Output::from(std::io::stdout()),
        ),
        LogTo::Stderr => (
            std::io::stderr().is_tty(),
            fern::Output::from(std::io::stderr()),
        ),
    };

    // Configure colors for each log line
    let level_colors = ColoredLevelConfig::new()
        .info(Color::Green)
        .error(Color::Red)
        .warn(Color::Yellow)
        .debug(Color::BrightBlack);

    fern::Dispatch::new()
        .format(move |out, message, record| {
            if isatty {
                let reset = "\x1B[0m";
                let level_color = level_colors.color(record.level());
                out.finish(format_args!("{reset}[{level_color}{reset}] {message}"));
            } else {
                out.finish(format_args!("[{}] {message}", record.level()));
            }
        })
        .level(level)
        .chain(output)
        .apply()
        .unwrap();
}

/// The existing directories that cargo writes the project's artifacts to.
fn artifact_directories(metadata: &Metadata) -> Vec<PathBuf> {
    // `build.build-dir` moves the intermediate artifacts, which are the ones we sweep, out of
    // the target directory. That still has to be swept, for what was built before the change.
    let target = metadata.target_directory.as_std_path();
    let build = metadata.build_directory.as_deref().map(Path::new);

    let directories: Vec<_> = std::iter::once(target)
        .chain(build.filter(|build| *build != target))
        .collect();
    directories
        .iter()
        // Sweeping a directory includes everything below it.
        .filter(|dir| {
            !directories
                .iter()
                .any(|other| other != *dir && dir.starts_with(other))
        })
        .filter(|dir| dir.exists())
        .map(|dir| dir.to_path_buf())
        .collect()
}

/// is a `DirEntry` a unix stile hidden file, ie starts with `.`
fn is_hidden(entry: &walkdir::DirEntry) -> bool {
    entry
        .file_name()
        .to_str()
        .is_some_and(|s| s.starts_with('.'))
}

/// Find all cargo project under the given root path.
fn find_cargo_projects(root: &Path, include_hidden: bool) -> Vec<Metadata> {
    let mut target_paths = HashSet::new();
    let mut projects: Vec<Metadata> = vec![];

    let mut iter = WalkDir::new(root).min_depth(1).into_iter();

    while let Some(entry) = iter.next() {
        if let Ok(entry) = entry {
            if entry.file_type().is_dir() {
                if !include_hidden && is_hidden(&entry) {
                    debug!("skip hidden folder {}", entry.path().display());
                    iter.skip_current_dir();
                    continue;
                }
                if entry.path().ancestors().any(|a| target_paths.contains(a)) {
                    // no reason to look at the contents of something we are already cleaning.
                    // Yes ancestors is a inefficient way to check. We can use a trie or something if it is slow.
                    iter.skip_current_dir();
                    continue;
                }
            }
            if entry.file_name() != "Cargo.toml" {
                continue;
            }
            if let Ok(metadata) = metadata(entry.path()) {
                target_paths.extend(artifact_directories(&metadata));
                // Every member of a workspace leads to the same project.
                if !projects
                    .iter()
                    .any(|project| project.workspace_root == metadata.workspace_root)
                {
                    projects.push(metadata);
                }
                // Previously cargo-sweep skipped subdirectories here, but it is valid for
                // subdirectories to contain cargo roots.
            }
        }
    }
    projects
}

fn metadata(path: &Path) -> Result<Metadata, Error> {
    let manifest_path = if path.file_name().and_then(OsStr::to_str) == Some("Cargo.toml") {
        path.to_owned()
    } else {
        path.join("Cargo.toml")
    };

    MetadataCommand::new()
        .manifest_path(manifest_path)
        .no_deps()
        .exec()
}

/// A directory to sweep, and how.
#[derive(Debug, PartialEq)]
struct Target {
    directory: PathBuf,
    rules: Rules,
}

fn targets(projects: Vec<(Metadata, Rules)>) -> Vec<Target> {
    let mut targets = vec![];
    for (metadata, rules) in projects {
        for directory in artifact_directories(&metadata) {
            let target = Target {
                directory,
                rules: rules.clone(),
            };
            // Projects can share a directory. It has to be swept again only for other rules.
            if !targets.contains(&target) {
                targets.push(target);
            }
        }
    }
    targets
}

fn missing_rules() -> String {
    format!(
        "no criterion given: pass one of --stamp, --file, --all, --time, --installed, \
        --toolchains or --maxsize, or add a `{WORKSPACE_TABLE}` table \
        (`{PACKAGE_TABLE}` for a package without a workspace) to Cargo.toml"
    )
}

/// Everything is checked before the first project gets swept.
fn configured_rules(project: Metadata) -> anyhow::Result<(Metadata, Rules)> {
    let rules = Rules::from_metadata(&project)?
        .with_context(missing_rules)
        .with_context(|| format!("no rules for \"{}\"", project.workspace_root))?;
    Ok((project, rules))
}

/// The rules that every one of the projects gets swept by. `timestamp_dir` has the timestamp
/// file, if that is the criterion.
fn with_rules(
    projects: Vec<Metadata>,
    criterion: Criterion,
    timestamp_dir: &Path,
    mode: Mode,
) -> anyhow::Result<Vec<(Metadata, Rules)>> {
    let rule = match criterion {
        Criterion::ProjectConfig => return projects.into_iter().map(configured_rules).collect(),
        Criterion::Rule(rule) => rule,
        Criterion::TimestampFile => {
            let timestamp = Timestamp::load(timestamp_dir, mode == Mode::DryRun)?;
            Rule::UnusedFor(Duration::from(timestamp))
        }
    };
    let rules = Rules::from(rule);
    Ok(projects
        .into_iter()
        .map(|project| (project, rules.clone()))
        .collect())
}

/// Most of the projects that a search finds may have nothing to do with us, so unlike for those
/// that are passed explicitly, not all of them have to be configured.
fn drop_unconfigured(projects: Vec<Metadata>) -> anyhow::Result<Vec<Metadata>> {
    let mut configured = vec![];
    for project in projects {
        if Rules::from_metadata(&project)?.is_some() {
            configured.push(project);
        } else {
            info!("No rules, skipped: \"{}\"", project.workspace_root);
        }
    }
    if configured.is_empty() {
        bail!(missing_rules());
    }
    Ok(configured)
}

fn resolve(
    rule: &Rule,
    toolchain_hashes: &mut HashMap<Toolchains, HashSet<u64>>,
) -> anyhow::Result<sweep::Criterion> {
    Ok(match rule {
        Rule::UnusedFor(duration) => sweep::Criterion::UnusedFor(*duration),
        Rule::MaxSize(size) => sweep::Criterion::MaxSize(*size),
        Rule::NotBuiltWith(toolchains) => {
            // Runs every installed `rustc`, so don't repeat it for every project.
            let hashes = match toolchain_hashes.get(toolchains) {
                Some(hashes) => hashes.clone(),
                None => {
                    let hashes = hash_toolchains(toolchains)?;
                    toolchain_hashes.insert(toolchains.clone(), hashes.clone());
                    hashes
                }
            };
            sweep::Criterion::NotBuiltWith(hashes)
        }
    })
}

/// Failures are only logged, with the given level. One does not stop the rest.
fn sweep_targets(targets: &[Target], mode: Mode, failure_level: Level) {
    let mut toolchain_hashes = HashMap::new();
    let resolved: anyhow::Result<Vec<_>> = targets
        .iter()
        .map(|target| {
            let criteria = target
                .rules
                .iter()
                .map(|rule| resolve(rule, &mut toolchain_hashes))
                .collect::<anyhow::Result<Vec<_>>>()?;
            Ok((&target.directory, criteria))
        })
        .collect();
    let resolved = match resolved {
        Ok(resolved) => resolved,
        Err(e) => {
            log!(
                failure_level,
                "{:?}",
                e.context("Failed to load toolchains.")
            );
            return;
        }
    };

    let action = match mode {
        Mode::DryRun => "Would clean",
        Mode::Remove => "Cleaned",
    };
    let mut total_cleaned = 0;
    for (directory, criteria) in &resolved {
        match sweep(directory, criteria, mode) {
            Ok(cleaned_amount) => {
                info!(
                    "{action}: {} from \"{}\"",
                    format_bytes_or_nothing(cleaned_amount),
                    directory.display()
                );
                total_cleaned += cleaned_amount;
            }
            Err(e) => log!(
                failure_level,
                "{:?}",
                e.context(format!("Failed to clean \"{}\"", directory.display()))
            ),
        }
    }
    if resolved.len() > 1 {
        info!("Total amount: {}", format_bytes(total_cleaned));
    }
}

fn or_current_dir(paths: Vec<PathBuf>) -> anyhow::Result<Vec<PathBuf>> {
    Ok(if paths.is_empty() {
        vec![env::current_dir().context("Failed to get current directory")?]
    } else {
        paths
    })
}

fn store_timestamp(paths: Vec<PathBuf>) -> anyhow::Result<()> {
    // FIXME: Change to write to every passed in path instead of just the first one
    let [path] = or_current_dir(paths)?.try_into().map_err(|_| {
        anyhow::anyhow!("Using multiple paths and --stamp is currently unsupported")
    })?;
    debug!("Writing timestamp file in: {path:?}");
    Timestamp::new()
        .store(&path)
        .context("Failed to write timestamp file")
}

fn warn_if_never_built(project: &Metadata) {
    if artifact_directories(project).is_empty() {
        warn!(
            "Failed to clean \"{}\" as it does not exist.",
            project.target_directory
        );
    }
}

fn sweep_projects(projects: Projects, criterion: Criterion, mode: Mode) -> anyhow::Result<()> {
    let targets = match projects {
        Projects::Below {
            paths,
            include_hidden,
        } => {
            let paths = or_current_dir(paths)?;
            info!("Searching recursively for Rust project folders");
            let mut projects: Vec<_> = paths
                .iter()
                .flat_map(|path| find_cargo_projects(path, include_hidden))
                .collect();
            if criterion == Criterion::ProjectConfig {
                projects = drop_unconfigured(projects)?;
            }
            let mut targets = targets(with_rules(projects, criterion, &paths[0], mode)?);
            targets.sort_by(|a, b| a.directory.cmp(&b.directory));
            targets
        }
        Projects::At(paths) => {
            let paths = or_current_dir(paths)?;
            let projects = paths
                .iter()
                .map(|path| {
                    metadata(path).context(format!(
                        "Failed to gather metadata for \"{}\"",
                        path.display()
                    ))
                })
                .collect::<anyhow::Result<Vec<_>>>()?;
            projects.iter().for_each(warn_if_never_built);
            targets(with_rules(projects, criterion, &paths[0], mode)?)
        }
    };
    sweep_targets(&targets, mode, Level::Error);
    Ok(())
}

fn sweep_current_project(criterion: Criterion, mode: Mode) -> anyhow::Result<()> {
    // Without a manifest path, cargo looks for the project the same way as for the command.
    let project = MetadataCommand::new()
        .no_deps()
        .exec()
        .context("Failed to gather metadata for the current project")?;
    warn_if_never_built(&project);
    let directory = env::current_dir().context("Failed to get current directory")?;
    let targets = targets(with_rules(vec![project], criterion, &directory, mode)?);
    sweep_targets(&targets, mode, Level::Warn);
    Ok(())
}

fn exit_code(status: ExitStatus) -> i32 {
    #[cfg(unix)]
    if let Some(signal) = std::os::unix::process::ExitStatusExt::signal(&status) {
        // Same as what a shell reports for it.
        return 128 + signal;
    }
    status.code().unwrap_or(1)
}

fn run_cargo(args: &[OsString]) -> anyhow::Result<ExitStatus> {
    // Set by cargo for its subcommands, so that they use the same toolchain.
    let cargo = env::var_os("CARGO").unwrap_or_else(|| "cargo".into());
    Command::new(&cargo)
        .args(args)
        .status()
        .with_context(|| format!("failed to run \"{}\"", cargo.display()))
}

fn main() -> anyhow::Result<()> {
    let Invocation { action, verbose } = cli::parse();
    setup_logging(
        verbose,
        match action {
            Action::Run { .. } => LogTo::Stderr,
            Action::Stamp { .. } | Action::Sweep { .. } => LogTo::Stdout,
        },
    );

    match action {
        Action::Stamp { paths } => store_timestamp(paths),
        Action::Sweep {
            projects,
            criterion,
            mode,
        } => sweep_projects(projects, criterion, mode),
        Action::Run {
            cargo_args,
            criterion,
            mode,
        } => {
            let status = run_cargo(&cargo_args)?;
            if let Err(e) = sweep_current_project(criterion, mode) {
                warn!("{:?}", e.context("Nothing was cleaned"));
            }
            std::process::exit(exit_code(status))
        }
    }
}
