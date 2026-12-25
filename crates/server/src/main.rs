use std::io::BufWriter;
use std::path::PathBuf;
use std::process::ExitCode;

use anyhow::{Context, Result, bail};
use clap::{Parser, Subcommand};
use lore_server::db::Store;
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
}

fn run(cli: Cli) -> Result<()> {
    let user = cli
        .user
        .map(|u| u.trim().to_string())
        .filter(|u| !u.is_empty());
    let Some(user) = user else {
        bail!("user identity must be provided via --user or $USER");
    };

    match cli.command.unwrap_or(Command::Serve) {
        Command::Serve => {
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
