//! `clap` v4 command-line definition for `seed-sandbox`.

use clap::Parser;

fn parse_non_empty_user(raw: &str) -> Result<String, String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        Err("user must not be empty".to_string())
    } else {
        Ok(trimmed.to_string())
    }
}

#[derive(Debug, Parser, PartialEq, Eq)]
#[command(
    name = "seed-sandbox",
    about = "Standalone visual stress-test sandbox for lore / lored",
    long_about = "Standalone visual stress-test sandbox for lore / lored.\n\
                  All cloned repos, bare repos, and SQLite state live strictly under /tmp/lore-sandbox."
)]
pub struct Cli {
    /// Wipe /tmp/lore-sandbox completely before rebuilding.
    #[arg(long)]
    pub reset: bool,

    /// Skip network calls; generate local synthetic repos & issues.
    #[arg(long)]
    pub offline: bool,

    /// Seed and verify, print cheat sheet + launch command, and exit.
    #[arg(long = "no-launch")]
    pub no_launch: bool,

    /// Skip 'cargo build' when binaries already exist.
    #[arg(long = "skip-build")]
    pub skip_build: bool,

    /// Build and run release binaries (lore + lored).
    #[arg(long)]
    pub release: bool,

    /// GitHub owner/repo for primary repo.
    #[arg(long = "primary-repo", default_value = "BurntSushi/ripgrep")]
    pub primary_repo: String,

    /// GitHub owner/repo for secondary repo.
    #[arg(long = "secondary-repo", default_value = "ratatui/ratatui")]
    pub secondary_repo: String,

    /// Persona used when launching lore.
    #[arg(long, default_value = "alice", value_parser = parse_non_empty_user)]
    pub user: String,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_defaults() {
        let cli = Cli::try_parse_from(["seed-sandbox"]).unwrap();
        assert_eq!(
            cli,
            Cli {
                reset: false,
                offline: false,
                no_launch: false,
                skip_build: false,
                release: false,
                primary_repo: "BurntSushi/ripgrep".to_string(),
                secondary_repo: "ratatui/ratatui".to_string(),
                user: "alice".to_string(),
            }
        );
    }

    #[test]
    fn parses_all_flags() {
        let cli = Cli::try_parse_from([
            "seed-sandbox",
            "--reset",
            "--offline",
            "--no-launch",
            "--skip-build",
            "--release",
            "--primary-repo",
            "org/primary",
            "--secondary-repo",
            "org/secondary",
            "--user",
            "bob",
        ])
        .unwrap();
        assert_eq!(
            cli,
            Cli {
                reset: true,
                offline: true,
                no_launch: true,
                skip_build: true,
                release: true,
                primary_repo: "org/primary".to_string(),
                secondary_repo: "org/secondary".to_string(),
                user: "bob".to_string(),
            }
        );
    }

    #[test]
    fn rejects_blank_user() {
        assert!(Cli::try_parse_from(["seed-sandbox", "--user", ""]).is_err());
        assert!(Cli::try_parse_from(["seed-sandbox", "--user", "   "]).is_err());
    }
}
