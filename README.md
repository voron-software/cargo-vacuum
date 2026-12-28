# cargo-vacuum

`cargo-vacuum` is a Cargo subcommand for deleting old or unused build artifacts from `target/` without doing a full `cargo clean`.

It is a maintained fork of [`cargo-sweep`](https://github.com/holmgr/cargo-sweep), created by Viktor Holmgren, and adds support for the build directory layout that is the default since Cargo 1.100.

It is useful when you want to:

- shrink large `target/` directories
- avoid bloated CI caches
- clean many Rust projects at once
- keep `target/` small automatically, by cleaning after every build

## Why use it?

`cargo clean` removes everything, `cargo-vacuum` lets you clean more selectively.

For example, you can remove artifacts:

- older than a number of days
- not built by currently installed toolchains
- until a `target/` directory drops below a size limit

If `build.build-dir` places the build directory outside of `target/`, both directories are cleaned.

## Install

```bash
cargo install cargo-vacuum
```

After installation, use it as a Cargo subcommand:

```bash
cargo vacuum --help
```

## Quick examples

Clean artifacts older than 30 days in the current project:

```bash
cargo vacuum --time 30
```

Preview what would be deleted:

```bash
cargo vacuum --dry-run --time 30
```

Clean artifacts not built by currently installed Rust toolchains:

```bash
cargo vacuum --installed
```

Keep only artifacts for specific toolchains, named exactly as `rustup toolchain list` prints them:

```bash
cargo vacuum --toolchains stable-x86_64-unknown-linux-gnu,nightly-x86_64-unknown-linux-gnu
```

Shrink `target/` until it is below 10 GiB:

```bash
cargo vacuum --maxsize 10GiB
```

Clean everything in a specific project:

```bash
cargo vacuum --all path/to/project
```

Recursively clean all Cargo projects under a directory:

```bash
cargo vacuum --recursive --time 30 path/to/workspace-root
```

## Rules in `Cargo.toml`

Without an option that selects what to remove, `cargo vacuum` uses the rules in the workspace's `Cargo.toml`:

```toml
[workspace.metadata.vacuum]
time = 14
installed = true
maxsize = "20GiB"
```

A package without a workspace uses `[package.metadata.vacuum]` instead.

| Key | Value | Same as |
| --- | --- | --- |
| `time` | days, as an integer | `--time` |
| `installed` | `true` or `false` | `--installed` |
| `maxsize` | string with a unit, or a number in MB | `--maxsize` |

All rules that are set are applied, always in this order. `maxsize` therefore only removes what is still too much after the others. `--dry-run` takes that into account as well.

- An option on the command line replaces the rules completely, they are never combined.
- Unknown keys, values of the wrong type and a table without any rule are errors, and nothing is cleaned.
- With several paths, every project needs rules and is cleaned by its own. `--recursive` skips projects without rules.

## As a post-build step

Cargo has no post-build hooks. `cargo vacuum run` takes their place: it runs a cargo command and then cleans the current project.

```bash
cargo vacuum run -- build --release
```

With rules in `Cargo.toml` and an alias in the project's `.cargo/config.toml`, this needs no extra typing:

```toml
[alias]
b = "vacuum run -- build"
t = "vacuum run -- test"
```

`cargo b --release` now builds and then cleans. Cargo does not allow an alias to replace a built-in command, so `cargo build` itself never cleans.

- The exit code is that of the cargo command. If cleaning fails, or there are no rules, that is only a warning.
- Cleaning also happens after a failed command.
- Messages from `cargo-vacuum` go to stderr, so the output of the command can still be parsed, for example with `--message-format=json`.
- Options for cleaning go before `run`, for example `cargo vacuum --maxsize 10GiB run -- build`.
- `--target-dir` and `--manifest-path` in the cargo command do not change what gets cleaned. Use `CARGO_TARGET_DIR` or `build.target-dir`, and run the command inside of the project.

Set `maxsize` well above the size of a complete build. Otherwise artifacts that the next build needs get removed every time.

`time` relies on the access times of files. On a file system mounted with `noatime` they are not updated, and artifacts that are still in use get removed and rebuilt.

## Running builds

`cargo-vacuum` takes the same lock as Cargo for every profile, such as `debug`, before it removes anything from it. If a build is using the profile, it is skipped with a warning and the others are cleaned. It also does not count towards `--maxsize` then. A build that starts while a profile is being cleaned waits until that is done.

`--dry-run` takes no locks. Neither does Cargo on NFS, so do not clean there during a build.

## Timestamp workflow

If you want to keep only artifacts used after a certain point in time:

```bash
cargo vacuum --stamp

# run builds, tests, benches, etc.

cargo vacuum --file
```

This writes a timestamp marker, `vacuum.timestamp`, then later removes artifacts older than that marker.

## Toolchain behavior

In a `rustup` environment, `cargo-vacuum` can identify artifacts from installed toolchains.

If `rustup` is unavailable, `--installed` falls back to invoking `rustc` directly.

## Help

For full usage:

```bash
cargo vacuum --help
```

Standalone binary help:

```bash
cargo-vacuum --help
```

## Alternatives

- `cargo clean` (built-in).
- [`cargo-clean-all`](https://github.com/dnlmlr/cargo-clean-all).
