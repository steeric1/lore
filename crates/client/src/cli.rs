//! `clap` v4 command-line definition for `lore`.
//!
//! # Cross-Slice Contract
//! - `lore` (no args) and `lore <id>` on an interactive TTY launch the Slice 3 Ratatui TUI.
//! - `lore <id>` on non-TTY stdout prints plain Markdown from stored snapshots.
//! - `lore ls` accepts `--repo <name>` (mutually exclusive with `--all-repos`) in addition to
//!   the filter flags in `SPEC.md` §5.

use clap::{Args, CommandFactory, Parser, Subcommand};
use lore_protocol::{DigestFormat, ItemKind};

fn parse_item_id(raw: &str) -> Result<i64, String> {
    let trimmed = raw.trim().strip_prefix('#').unwrap_or(raw.trim());
    let id: i64 = trimmed
        .parse()
        .map_err(|_| format!("invalid item id '{raw}'; expected a positive integer"))?;
    if id <= 0 {
        return Err(format!(
            "invalid item id '{raw}'; expected a positive integer"
        ));
    }
    Ok(id)
}

#[derive(Debug, Parser, PartialEq, Eq)]
#[command(
    name = "lore",
    version,
    about = "Lightweight issue & discussion tracker for bare Git repos",
    subcommand_precedence_over_arg = true
)]
pub struct Cli {
    /// Log protocol requests, responses, and diagnostics with timestamps (and enable the TUI log modal).
    #[arg(short = 'v', long = "verbose", global = true)]
    pub verbose: bool,

    /// Thread ID to open (or print as Markdown when stdout is not a TTY).
    #[arg(value_name = "ID", value_parser = parse_item_id)]
    pub item_id: Option<i64>,

    #[command(subcommand)]
    pub command: Option<Command>,
}

impl Cli {
    /// Rejects ambiguous combinations of positional `ID` and a subcommand.
    pub fn validate_parsed(self) -> Result<Self, clap::Error> {
        if self.item_id.is_some() && self.command.is_some() {
            return Err(Self::command().error(
                clap::error::ErrorKind::ArgumentConflict,
                "cannot specify both an item ID and a subcommand",
            ));
        }
        Ok(self)
    }

    /// Parses and validates CLI arguments from an explicit iterator.
    pub fn try_parse_validated_from<I, T>(itr: I) -> Result<Self, clap::Error>
    where
        I: IntoIterator<Item = T>,
        T: Into<std::ffi::OsString> + Clone,
    {
        Self::try_parse_from(itr)?.validate_parsed()
    }

    /// Parses and validates process CLI arguments, exiting with clap diagnostics on error.
    pub fn parse_validated() -> Self {
        Self::try_parse_validated_from(std::env::args_os()).unwrap_or_else(|err| err.exit())
    }
}

#[derive(Debug, Subcommand, PartialEq, Eq)]
pub enum Command {
    /// Create a new issue or discussion.
    New(NewArgs),
    /// List issues and discussions.
    Ls(LsArgs),
    /// Print an activity digest for recent updates.
    Digest(DigestArgs),
}

#[derive(Debug, Args, PartialEq, Eq)]
pub struct NewArgs {
    /// Title of the new issue or discussion.
    pub title: String,

    /// Create a discussion instead of an issue.
    #[arg(short = 'd', long = "discussion")]
    pub discussion: bool,

    /// Open $EDITOR to compose the Markdown body.
    #[arg(short = 'e', long = "edit")]
    pub edit: bool,

    /// Tag to attach (repeatable).
    #[arg(short = 't', long = "tag")]
    pub tags: Vec<String>,

    /// Code reference spec to snapshot (repeatable, e.g. src/lib.rs:10-25).
    #[arg(long = "ref")]
    pub refs: Vec<String>,

    /// Target repository name (defaults to current Git repo).
    #[arg(long = "repo")]
    pub repo: Option<String>,
}

#[derive(Debug, Args, PartialEq, Eq)]
pub struct LsArgs {
    /// Show items across all repositories.
    #[arg(long = "all-repos")]
    pub all_repos: bool,

    /// Filter to a specific repository name.
    #[arg(long = "repo", conflicts_with = "all_repos")]
    pub repo: Option<String>,

    /// Show closed items instead of open items.
    #[arg(long = "closed")]
    pub closed: bool,

    /// Show both open and closed items.
    #[arg(long = "all-status", conflicts_with = "closed")]
    pub all_status: bool,

    /// Filter by item kind (issue or discussion).
    #[arg(long = "kind")]
    pub kind: Option<ItemKind>,

    /// Filter by tag.
    #[arg(long = "tag")]
    pub tag: Option<String>,

    /// Full-text search query.
    #[arg(long = "search")]
    pub search: Option<String>,
}

#[derive(Debug, Args, PartialEq, Eq)]
pub struct DigestArgs {
    /// Activity lookback duration (e.g. 24h, 7d, 30m).
    #[arg(long = "since", default_value = "24h")]
    pub since: String,

    /// Optional repository filter.
    #[arg(long = "repo")]
    pub repo: Option<String>,

    /// Output format: text or slack-mrkdwn.
    #[arg(long = "format", default_value = "text")]
    pub format: DigestFormat,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parse_top_level_and_item_id() {
        assert_eq!(
            Cli::try_parse_validated_from(["lore"]).unwrap(),
            Cli {
                verbose: false,
                item_id: None,
                command: None,
            }
        );
        assert_eq!(
            Cli::try_parse_validated_from(["lore", "42"]).unwrap(),
            Cli {
                verbose: false,
                item_id: Some(42),
                command: None,
            }
        );
        assert_eq!(
            Cli::try_parse_validated_from(["lore", "#42"]).unwrap(),
            Cli {
                verbose: false,
                item_id: Some(42),
                command: None,
            }
        );
        assert!(Cli::try_parse_validated_from(["lore", "0"]).is_err());
        assert!(Cli::try_parse_validated_from(["lore", "-5"]).is_err());
        assert!(Cli::try_parse_validated_from(["lore", "42", "ls"]).is_err());
        assert!(Cli::try_parse_validated_from(["lore", "--verbose", "42", "ls"]).is_err());
    }

    #[test]
    fn parse_verbose_flag_positions() {
        assert_eq!(
            Cli::try_parse_validated_from(["lore", "--verbose"]).unwrap(),
            Cli {
                verbose: true,
                item_id: None,
                command: None,
            }
        );
        assert_eq!(
            Cli::try_parse_validated_from(["lore", "-v"]).unwrap(),
            Cli {
                verbose: true,
                item_id: None,
                command: None,
            }
        );
        assert_eq!(
            Cli::try_parse_validated_from(["lore", "--verbose", "42"]).unwrap(),
            Cli {
                verbose: true,
                item_id: Some(42),
                command: None,
            }
        );
        assert_eq!(
            Cli::try_parse_validated_from(["lore", "42", "--verbose"]).unwrap(),
            Cli {
                verbose: true,
                item_id: Some(42),
                command: None,
            }
        );

        let ls_before = Cli::try_parse_validated_from(["lore", "--verbose", "ls"]).unwrap();
        assert!(ls_before.verbose);
        assert!(matches!(ls_before.command, Some(Command::Ls(_))));

        let ls_after = Cli::try_parse_validated_from(["lore", "ls", "--verbose"]).unwrap();
        assert!(ls_after.verbose);
        assert!(matches!(ls_after.command, Some(Command::Ls(_))));

        let new_before =
            Cli::try_parse_validated_from(["lore", "--verbose", "new", "Title"]).unwrap();
        assert!(new_before.verbose);
        assert!(matches!(new_before.command, Some(Command::New(_))));

        let new_after = Cli::try_parse_validated_from(["lore", "new", "-v", "Title"]).unwrap();
        assert!(new_after.verbose);
        assert!(matches!(new_after.command, Some(Command::New(_))));

        let digest_before = Cli::try_parse_validated_from(["lore", "--verbose", "digest"]).unwrap();
        assert!(digest_before.verbose);
        assert!(matches!(digest_before.command, Some(Command::Digest(_))));

        let digest_after = Cli::try_parse_validated_from(["lore", "digest", "--verbose"]).unwrap();
        assert!(digest_after.verbose);
        assert!(matches!(digest_after.command, Some(Command::Digest(_))));
    }

    #[test]
    fn parse_new_ls_and_digest() {
        let new_cli = Cli::try_parse_from([
            "lore",
            "new",
            "-d",
            "-e",
            "-t",
            "api",
            "--tag",
            "ops",
            "--ref",
            "src/a.rs:1-5",
            "--ref",
            "src/b.rs:9",
            "--repo",
            "billing",
            "Retry backoff",
        ])
        .unwrap();
        assert_eq!(
            new_cli.command,
            Some(Command::New(NewArgs {
                title: "Retry backoff".to_string(),
                discussion: true,
                edit: true,
                tags: vec!["api".to_string(), "ops".to_string()],
                refs: vec!["src/a.rs:1-5".to_string(), "src/b.rs:9".to_string()],
                repo: Some("billing".to_string()),
            }))
        );

        let ls_cli = Cli::try_parse_from([
            "lore",
            "ls",
            "--repo",
            "billing",
            "--closed",
            "--kind",
            "discussion",
            "--tag",
            "rfc",
            "--search",
            "retry",
        ])
        .unwrap();
        assert_eq!(
            ls_cli.command,
            Some(Command::Ls(LsArgs {
                all_repos: false,
                repo: Some("billing".to_string()),
                closed: true,
                all_status: false,
                kind: Some(ItemKind::Discussion),
                tag: Some("rfc".to_string()),
                search: Some("retry".to_string()),
            }))
        );

        assert!(Cli::try_parse_from(["lore", "ls", "--repo", "a", "--all-repos"]).is_err());
        assert!(Cli::try_parse_from(["lore", "ls", "--closed", "--all-status"]).is_err());

        let digest_cli = Cli::try_parse_from([
            "lore",
            "digest",
            "--since",
            "7d",
            "--repo",
            "billing",
            "--format",
            "slack-mrkdwn",
        ])
        .unwrap();
        assert_eq!(
            digest_cli.command,
            Some(Command::Digest(DigestArgs {
                since: "7d".to_string(),
                repo: Some("billing".to_string()),
                format: DigestFormat::SlackMrkdwn,
            }))
        );
    }
}
