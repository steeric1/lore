use std::net::SocketAddr;
use std::path::PathBuf;
use std::process::ExitCode;

use anyhow::{Context, Result};
use clap::Parser;
use lore_server::db::ReadOnlyStore;
use lore_web::markdown::prewarm_syntax_assets;
use lore_web::{AppState, build_router};
use tokio::net::TcpListener;

#[derive(Debug, Parser)]
#[command(name = "lore-web", version, about = "Read-only web companion for lore")]
struct Cli {
    /// Path to the lore SQLite database file.
    #[arg(long, env = "LORE_DB", default_value = "lore.db")]
    db: PathBuf,

    /// Socket address to bind (defaults to loopback only).
    #[arg(long, env = "LORE_WEB_BIND", default_value = "127.0.0.1:8080")]
    bind: SocketAddr,

    /// Optional directory containing bare Git repositories (`<repo>.git`) for @ref staleness badges.
    #[arg(long, env = "LORE_REPOS_DIR")]
    repos_dir: Option<PathBuf>,
}

async fn shutdown_signal() {
    let ctrl_c = async {
        let _ = tokio::signal::ctrl_c().await;
    };

    #[cfg(unix)]
    let terminate = async {
        if let Ok(mut sigterm) =
            tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate())
        {
            sigterm.recv().await;
        } else {
            std::future::pending::<()>().await;
        }
    };

    #[cfg(not(unix))]
    let terminate = std::future::pending::<()>();

    tokio::select! {
        () = ctrl_c => {}
        () = terminate => {}
    }
}

async fn run(cli: Cli) -> Result<()> {
    // Fail fast before binding if the database is missing, unreadable, or uninitialized.
    let db_check = cli.db.clone();
    tokio::task::spawn_blocking(move || -> Result<()> {
        let store = ReadOnlyStore::open(&db_check).with_context(|| {
            format!(
                "failed to open database read-only at '{}'",
                db_check.display()
            )
        })?;
        store.check_health().with_context(|| {
            format!("database health check failed for '{}'", db_check.display())
        })?;
        Ok(())
    })
    .await
    .context("startup database check task failed")??;

    // Pre-warm syntect grammars/theme off the async executor.
    let _ = tokio::task::spawn_blocking(prewarm_syntax_assets).await;

    let state = AppState::new(cli.db, cli.repos_dir);
    let app = build_router(state);

    let listener = TcpListener::bind(cli.bind)
        .await
        .with_context(|| format!("failed to bind '{}'", cli.bind))?;
    let local_addr = listener
        .local_addr()
        .context("failed to read bound socket address")?;
    eprintln!("lore-web: listening on http://{local_addr} (read-only)");

    axum::serve(listener, app)
        .with_graceful_shutdown(shutdown_signal())
        .await
        .context("HTTP server failed")?;
    Ok(())
}

#[tokio::main]
async fn main() -> ExitCode {
    let cli = Cli::parse();
    if let Err(err) = run(cli).await {
        eprintln!("lore-web: {err:#}");
        return ExitCode::FAILURE;
    }
    ExitCode::SUCCESS
}
