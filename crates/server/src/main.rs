use std::io::{BufWriter, Write};
use std::path::PathBuf;
use std::process::ExitCode;

use anyhow::{Context, Result, bail};
use clap::{Parser, Subcommand};
use lore_protocol::{DigestFormat, format_digest, parse_duration_secs};
use lore_server::db::{Store, compute_since_utc};
use lore_server::server::{ServerConfig, run_session};

#[derive(Debug, Parser)]
#[command(name = "lored", version, about = "NDJSON server for lore")]
struct Cli {
    /// Path to the SQLite database file.
    #[arg(long, env = "LORE_DB", default_value = "lore.db", global = true)]
    db: PathBuf,

    /// Authenticated user identity (defaults to $USER).
    #[arg(long, env = "USER", global = true)]
    user: Option<String>,

    /// Directory containing bare Git repositories (`<repo>.git`) for fallback @ref resolution.
    #[arg(long, env = "LORE_REPOS_DIR", global = true)]
    repos_dir: Option<PathBuf>,

    #[command(subcommand)]
    command: Option<Command>,
}

#[derive(Debug, Subcommand)]
enum Command {
    /// Run the NDJSON server loop over stdin/stdout (default).
    Serve,
    /// Print an activity digest directly from the SQLite database.
    Digest {
        /// Activity lookback duration (e.g. 24h, 7d, 30m).
        #[arg(long, default_value = "24h")]
        since: String,
        /// Optional repository filter.
        #[arg(long)]
        repo: Option<String>,
        /// Output format: text or slack-mrkdwn.
        #[arg(long, default_value = "text")]
        format: DigestFormat,
    },
}

fn run(cli: Cli) -> Result<()> {
    match cli.command.unwrap_or(Command::Serve) {
        Command::Serve => {
            let user = cli
                .user
                .map(|u| u.trim().to_string())
                .filter(|u| !u.is_empty());
            let Some(user) = user else {
                bail!("user identity must be provided via --user or $USER");
            };

            let mut store = Store::open(&cli.db)
                .with_context(|| format!("failed to open database at '{}'", cli.db.display()))?;
            let config = ServerConfig {
                user,
                repos_dir: cli.repos_dir,
            };
            let stdin = std::io::stdin().lock();
            let stdout = BufWriter::new(std::io::stdout().lock());
            run_session(stdin, stdout, &mut store, &config)
                .context("NDJSON server session failed")?;
        }
        Command::Digest {
            since,
            repo,
            format,
        } => {
            let since_secs = parse_duration_secs(&since)
                .with_context(|| format!("invalid --since value '{since}'"))?;
            let since_utc = compute_since_utc(since_secs).context("invalid digest window")?;
            let store = Store::open(&cli.db)
                .with_context(|| format!("failed to open database at '{}'", cli.db.display()))?;
            let report = store
                .digest(&since_utc, repo.as_deref())
                .context("failed to query digest")?;
            let formatted = format_digest(&report, format);
            if !formatted.is_empty() {
                let mut stdout = std::io::stdout().lock();
                stdout
                    .write_all(formatted.as_bytes())
                    .context("failed to write digest to stdout")?;
                stdout.flush().context("failed to flush stdout")?;
            }
        }
    }

    Ok(())
}

fn main() -> ExitCode {
    let cli = Cli::parse();
    if let Err(err) = run(cli) {
        eprintln!("lored: {err:#}");
        return ExitCode::FAILURE;
    }
    ExitCode::SUCCESS
}
