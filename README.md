# cargo-vacuum

`cargo-vacuum` is a Cargo subcommand for deleting old or unused build artifacts from `target/` without doing a full `cargo clean`.

It is a maintained fork of [`cargo-sweep`](https://github.com/holmgr/cargo-sweep), created by Viktor Holmgren, and adds support for the build directory layout that is the default since Cargo 1.100.

It is useful when you want to:

- shrink large `target/` directories
- avoid bloated CI caches
- clean many Rust projects at once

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
