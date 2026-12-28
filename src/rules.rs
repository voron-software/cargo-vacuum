//! What to sweep, from the command line or from the project's manifest.

use anyhow::{anyhow, Context, Result};
use cargo_metadata::Metadata;
use serde_derive::Deserialize;
use serde_json::Value;
use std::time::Duration;

const MEGABYTE: u64 = 1024 * 1024;

pub const WORKSPACE_TABLE: &str = "[workspace.metadata.vacuum]";
pub const PACKAGE_TABLE: &str = "[package.metadata.vacuum]";

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Rule {
    /// Remove what was not used for this long
    UnusedFor(Duration),
    /// Remove what was built by any other toolchain
    NotBuiltWith(Toolchains),
    /// Remove the oldest until the rest fits into this many bytes
    MaxSize(u64),
}

impl Rule {
    pub fn unused_for_days(days: u64) -> Self {
        Self::UnusedFor(Duration::from_secs(days.saturating_mul(24 * 3600)))
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub enum Toolchains {
    Installed,
    Named(Vec<String>),
}

/// At least one rule, in the order they are applied in.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Rules {
    first: Rule,
    rest: Vec<Rule>,
}

impl Rules {
    fn new(rules: impl IntoIterator<Item = Rule>) -> Option<Self> {
        let mut rules = rules.into_iter();
        Some(Self {
            first: rules.next()?,
            rest: rules.collect(),
        })
    }

    pub fn iter(&self) -> impl Iterator<Item = &Rule> {
        std::iter::once(&self.first).chain(&self.rest)
    }

    /// The rules in the manifest of a project, `None` if it has no table for them.
    pub fn from_metadata(metadata: &Metadata) -> Result<Option<Self>> {
        let workspace = metadata.workspace_metadata.get("vacuum");
        let package = metadata
            .root_package()
            .and_then(|package| package.metadata.get("vacuum"));

        workspace
            .map(|table| (WORKSPACE_TABLE, table))
            .or(package.map(|table| (PACKAGE_TABLE, table)))
            .map(|(name, table)| {
                Self::from_table(table).with_context(|| {
                    format!(
                        "invalid `{name}` in {}",
                        metadata.workspace_root.join("Cargo.toml")
                    )
                })
            })
            .transpose()
    }

    fn from_table(table: &Value) -> Result<Self> {
        // The values get parsed one by one, because serde doesn't say which one is wrong.
        #[derive(Deserialize)]
        #[serde(deny_unknown_fields)]
        struct Table {
            time: Option<Value>,
            installed: Option<Value>,
            maxsize: Option<Value>,
        }
        #[derive(Deserialize)]
        #[serde(untagged, expecting = "expected a string or a non-negative integer")]
        enum Size {
            Megabytes(u64),
            WithUnit(String),
        }

        let table: Table = serde_json::from_value(table.clone())?;
        let time = table
            .time
            .map(serde_json::from_value)
            .transpose()
            .context("`time`")?
            .map(Rule::unused_for_days);
        let installed = table
            .installed
            .map(serde_json::from_value)
            .transpose()
            .context("`installed`")?
            .and_then(|installed: bool| {
                installed.then_some(Rule::NotBuiltWith(Toolchains::Installed))
            });
        let maxsize = table
            .maxsize
            .map(|size| match serde_json::from_value(size)? {
                Size::Megabytes(size) => parse_size(&size.to_string()),
                Size::WithUnit(size) => parse_size(&size),
            })
            .transpose()
            .context("`maxsize`")?
            .map(Rule::MaxSize);

        // `maxsize` is last, so that it only removes what the others did not make room for.
        Self::new([time, installed, maxsize].into_iter().flatten())
            .context("no rule is set, expected `time`, `installed = true` or `maxsize`")
    }
}

impl From<Rule> for Rules {
    fn from(rule: Rule) -> Self {
        Self {
            first: rule,
            rest: vec![],
        }
    }
}

/// Accepts "MB" and "GB" as units, "MB" as in 1024 * 1024 bytes is the default.
pub fn parse_size(size: &str) -> Result<u64> {
    size.parse::<human_size::Size>()
        .ok()
        .map(human_size::Size::to_bytes)
        .or_else(|| size.parse::<u64>().ok()?.checked_mul(MEGABYTE))
        .ok_or_else(|| anyhow!("Failed to parse size '{size}'"))
}

#[cfg(test)]
mod tests {
    use super::*;
    use pretty_assertions::assert_eq;
    use serde_json::json;

    fn parse(table: Value) -> Result<Vec<Rule>, String> {
        Rules::from_table(&table)
            .map(|rules| rules.iter().cloned().collect())
            .map_err(|e| format!("{e:#}"))
    }

    #[test]
    fn order_is_fixed() {
        assert_eq!(
            parse(json!({"maxsize": "1GiB", "installed": true, "time": 2})),
            Ok(vec![
                Rule::UnusedFor(Duration::from_secs(2 * 24 * 3600)),
                Rule::NotBuiltWith(Toolchains::Installed),
                Rule::MaxSize(1024 * 1024 * 1024),
            ])
        );
    }

    #[test]
    fn size_has_the_syntax_of_the_flag() {
        for (size, expected) in [
            (json!(3), 3 * MEGABYTE),
            (json!("3"), 3 * MEGABYTE),
            (json!("3MB"), 3_000_000),
            (json!(0), 0),
        ] {
            assert_eq!(
                parse(json!({ "maxsize": size })),
                Ok(vec![Rule::MaxSize(expected)])
            );
        }
    }

    #[test]
    fn errors_name_the_key() {
        for (table, key) in [
            (json!({"time": 1, "tiem": 1}), "tiem"),
            (json!({"time": -1}), "`time`"),
            (json!({"time": 1.5}), "`time`"),
            (json!({"installed": "yes"}), "`installed`"),
            (json!({"maxsize": -1}), "`maxsize`"),
            (json!({"maxsize": "big"}), "`maxsize`"),
            (json!({"maxsize": u64::MAX}), "`maxsize`"),
            (json!({}), "no rule"),
            (json!({"installed": false}), "no rule"),
            (json!(7), "expected"),
        ] {
            let error = parse(table).unwrap_err();
            assert!(error.contains(key), "{error}");
        }
    }

    #[test]
    fn long_time_does_not_overflow() {
        assert_eq!(
            Rule::unused_for_days(u64::MAX),
            Rule::UnusedFor(Duration::from_secs(u64::MAX))
        );
    }
}
