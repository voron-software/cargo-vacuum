use clap::{error::ErrorKind, ArgGroup, CommandFactory, Parser};
use std::{ffi::OsString, path::PathBuf};

use crate::{
    rules::{parse_size, Rule, Toolchains},
    sweep::Mode,
};

/// Exits if the arguments are invalid or only ask for help.
pub fn parse() -> Invocation {
    VacuumArgs::parse()
        .into_args()
        .into_invocation()
        .unwrap_or_else(|e| e.exit())
}

/// What the arguments ask for.
#[derive(Debug, PartialEq)]
pub struct Invocation {
    pub action: Action,
    pub verbose: u8,
}

#[derive(Debug, PartialEq)]
pub enum Action {
    /// Write the timestamp file
    Stamp { paths: Vec<PathBuf> },
    Sweep {
        projects: Projects,
        criterion: Criterion,
        mode: Mode,
    },
    /// Run a cargo command and then sweep the current project
    Run {
        cargo_args: Vec<OsString>,
        criterion: Criterion,
        mode: Mode,
    },
}

/// The current dir is meant if there are no paths.
#[derive(Debug, PartialEq)]
pub enum Projects {
    At(Vec<PathBuf>),
    Below {
        paths: Vec<PathBuf>,
        include_hidden: bool,
    },
}

#[derive(Debug, PartialEq)]
pub enum Criterion {
    /// Written by `--stamp`
    TimestampFile,
    Rule(Rule),
    /// No criterion was given, so every project has to have rules in its manifest
    ProjectConfig,
}

#[derive(Parser)]
#[command(version, about)]
pub struct VacuumArgs {
    #[command(subcommand)]
    command: VacuumCommand,
}

impl VacuumArgs {
    fn into_args(self) -> Args {
        let VacuumCommand::Vacuum(args) = self.command;
        args
    }
}

#[derive(clap::Subcommand)]
pub enum VacuumCommand {
    Vacuum(Args),
}

#[derive(Parser, Debug)]
#[cfg_attr(test, derive(Default, PartialEq))]
#[command(
    about,
    version,
    // Would make it impossible to pass a path called `help`.
    disable_help_subcommand = true,
    subcommand_precedence_over_arg = true,
    after_help = "Without an option that selects what to remove, the rules in \
        `[workspace.metadata.vacuum]` in Cargo.toml are used.",
    group(
        ArgGroup::new("criterion")
            .args(["stamp", "file", "all", "time", "installed", "toolchains", "maxsize"])
    )
)]
pub struct Args {
    #[command(subcommand)]
    wrapper: Option<Wrapper>,

    /// Path to check
    path: Vec<PathBuf>,

    /// Dry run which will not delete any files
    #[arg(short, long)]
    dry_run: bool,

    /// Load timestamp file in the given path, cleaning everything older
    #[arg(short, long)]
    file: bool,

    #[arg(
        long,
        help = "The `recursive` flag defaults to ignoring directories \
            that start with a `.`, `.git` for example is unlikely to include a \
            Cargo project, this flag changes it to look in them"
    )]
    hidden: bool,

    /// Keep only artifacts made by Toolchains currently installed by rustup
    #[arg(short, long)]
    installed: bool,

    /// Remove oldest artifacts from the target folder until it's smaller than MAXSIZE
    ///
    /// Unit defaults to MB, examples: --maxsize 500, --maxsize 10GB
    #[arg(short, long, value_name = "MAXSIZE", value_parser = parse_size)]
    maxsize: Option<u64>,

    /// Apply on all projects below the given path
    #[arg(short, long)]
    recursive: bool,

    /// Store timestamp file at the given path, is used by file option
    #[arg(short, long)]
    stamp: bool,

    /// Delete only artifacts older than ... days
    #[arg(short, long, value_name = "DAYS")]
    time: Option<u64>,

    /// Apply on all provided projects
    #[arg(short, long)]
    all: bool,

    /// Toolchains currently installed by rustup that should have their artifacts kept
    #[arg(long, value_delimiter = ',')]
    toolchains: Vec<String>,

    /// Enable DEBUG logs (use twice for TRACE logs)
    #[arg(short, long, action = clap::ArgAction::Count)]
    verbose: u8,
}

#[derive(clap::Subcommand, Debug)]
#[cfg_attr(test, derive(PartialEq))]
enum Wrapper {
    /// Run a cargo command, then sweep the current project
    ///
    /// Exits with the code of the command, whether or not the sweep succeeds. Give the options
    /// for the sweep before `run`. To sweep a directory called `run`, pass it as `./run`.
    Run {
        /// Arguments for cargo, for example `build --release`
        #[arg(last = true, required = true, value_name = "CARGO_ARGS")]
        cargo_args: Vec<OsString>,
    },
}

impl Args {
    fn into_invocation(self) -> Result<Invocation, clap::Error> {
        let mode = if self.dry_run {
            Mode::DryRun
        } else {
            Mode::Remove
        };
        let criterion = self.criterion();
        let action = match self.wrapper {
            Some(Wrapper::Run { cargo_args }) => {
                let unsupported = [
                    ("--stamp", self.stamp),
                    ("--recursive", self.recursive),
                    ("--hidden", self.hidden),
                    ("[PATH]...", !self.path.is_empty()),
                ];
                if let Some((name, _)) = unsupported.iter().find(|(_, is_given)| *is_given) {
                    return Err(VacuumArgs::command().error(
                        ErrorKind::ArgumentConflict,
                        format!(
                            "'{name}' cannot be used with 'run', which sweeps the current project"
                        ),
                    ));
                }
                Action::Run {
                    cargo_args,
                    criterion,
                    mode,
                }
            }
            None if self.stamp => Action::Stamp { paths: self.path },
            None => Action::Sweep {
                projects: if self.recursive {
                    Projects::Below {
                        paths: self.path,
                        include_hidden: self.hidden,
                    }
                } else {
                    Projects::At(self.path)
                },
                criterion,
                mode,
            },
        };
        Ok(Invocation {
            action,
            verbose: self.verbose,
        })
    }

    /// Clap makes sure that there is at most one.
    fn criterion(&self) -> Criterion {
        let rule = if self.file {
            return Criterion::TimestampFile;
        } else if self.installed {
            Rule::NotBuiltWith(Toolchains::Installed)
        } else if !self.toolchains.is_empty() {
            Rule::NotBuiltWith(Toolchains::Named(self.toolchains.clone()))
        } else if self.all {
            Rule::unused_for_days(0)
        } else if let Some(days) = self.time {
            Rule::unused_for_days(days)
        } else if let Some(size) = self.maxsize {
            Rule::MaxSize(size)
        } else {
            return Criterion::ProjectConfig;
        };
        Criterion::Rule(rule)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Test helper for splitting arguments and providing them to clap
    fn parse(command: &str) -> Result<Args, clap::Error> {
        let command_args = command.split_whitespace();
        dbg!(VacuumArgs::try_parse_from(command_args).map(VacuumArgs::into_args))
    }

    fn action(command: &str) -> Result<Action, ErrorKind> {
        parse(command)
            .and_then(Args::into_invocation)
            .map(|invocation| invocation.action)
            .map_err(|e| e.kind())
    }

    #[test]
    fn test_run() {
        let run = |cargo_args: &[&str], criterion| {
            Ok(Action::Run {
                cargo_args: cargo_args.iter().map(Into::into).collect(),
                criterion,
                mode: Mode::Remove,
            })
        };
        assert_eq!(
            action("cargo vacuum run -- build --release"),
            run(&["build", "--release"], Criterion::ProjectConfig)
        );
        // Only the first separator is ours
        assert_eq!(
            action("cargo vacuum --time 0 run -- test -- --nocapture"),
            run(
                &["test", "--", "--nocapture"],
                Criterion::Rule(Rule::unused_for_days(0))
            )
        );

        assert_eq!(
            action("cargo vacuum run"),
            Err(ErrorKind::MissingRequiredArgument)
        );
        for args in ["--stamp", "--recursive", "--hidden", "path"] {
            assert_eq!(
                action(&format!("cargo vacuum {args} run -- build")),
                Err(ErrorKind::ArgumentConflict)
            );
        }
        for path in ["./run", "help"] {
            assert_eq!(
                action(&format!("cargo vacuum {path}")),
                Ok(Action::Sweep {
                    projects: Projects::At(vec![path.into()]),
                    criterion: Criterion::ProjectConfig,
                    mode: Mode::Remove,
                })
            );
        }
    }

    #[test]
    fn test_argparsing() {
        assert!(parse("cargo vacuum").is_ok());
        assert!(parse("cargo vacuum --installed").is_ok());
        assert!(parse("cargo vacuum --file").is_ok());
        assert!(parse("cargo vacuum --stamp").is_ok());
        assert!(parse("cargo vacuum --all").is_ok());
        assert!(parse("cargo vacuum --time 30").is_ok());
        assert!(parse("cargo vacuum --toolchains SAMPLE_TEXT").is_ok());
        assert!(parse("cargo vacuum --maxsize 100").is_ok());

        assert!(parse("cargo-vacuum vacuum").is_ok());
        assert!(parse("cargo-vacuum vacuum --installed").is_ok());
        assert!(parse("cargo-vacuum vacuum --file").is_ok());
        assert!(parse("cargo-vacuum vacuum --stamp").is_ok());
        assert!(parse("cargo-vacuum vacuum --all").is_ok());
        assert!(parse("cargo-vacuum vacuum --time 30").is_ok());
        assert!(parse("cargo-vacuum vacuum --toolchains SAMPLE_TEXT").is_ok());
        assert!(parse("cargo-vacuum vacuum --maxsize 100").is_ok());

        // Argument conflicts
        assert!(parse("cargo vacuum --installed --maxsize 100").is_err());
        assert!(parse("cargo vacuum --file --installed").is_err());
        assert!(parse("cargo vacuum --stamp --file").is_err());
        assert!(parse("cargo vacuum --time 30 --all").is_err());
        assert!(parse("cargo vacuum --time 30 --stamp").is_err());
        assert!(parse("cargo vacuum --toolchains SAMPLE_TEXT --time 30").is_err());
        assert!(parse("cargo vacuum --maxsize 100 --toolchains SAMPLE_TEXT").is_err());

        // Test if comma separated list is parsed correctly
        let args = Args {
            toolchains: ["1", "2", "3"].map(ToString::to_string).to_vec(),
            ..Args::default()
        };
        assert_eq!(args, parse("cargo vacuum --toolchains 1,2,3").unwrap());
    }

    #[test]
    fn test_maxsize_argument_parsing() {
        let test_data = [
            ("3", 3 * 1024 * 1024),
            ("3MB", 3 * 1000 * 1000),
            ("100", 100 * 1024 * 1024),
            ("100MB", 100 * 1000 * 1000),
            ("100MiB", 100 * 1024 * 1024),
            ("100GB", 100 * 1000 * 1000 * 1000),
            ("100GiB", 100 * 1024 * 1024 * 1024),
            ("700TB", 700 * 1000 * 1000 * 1000 * 1000),
            ("700TiB", 700 * 1024 * 1024 * 1024 * 1024),
        ];

        for (input, expected_size) in test_data {
            let input = format!("cargo-vacuum vacuum --maxsize {input}");
            let result = parse(&input).unwrap().criterion();

            if result != Criterion::Rule(Rule::MaxSize(expected_size)) {
                panic!(
                    "Test failed.\n\
                     Input: {input}\n\
                     Expected Size: {expected_size}\n\
                     Got this instead: {result:?}"
                );
            }
        }
    }
}
