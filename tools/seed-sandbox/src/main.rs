mod cli;
mod cmd;
mod git_fixtures;
mod github;
mod lored_client;
mod paths;
mod seed;

use std::fs;
use std::process::{Command, ExitCode, Stdio};

use anyhow::{Context, Result};
use clap::Parser;

use crate::cli::Cli;
use crate::cmd::{clean_env_for_sandbox, ensure_binaries};
use crate::git_fixtures::{
    clone_or_reuse_repo, commit_sha_of, create_offline_repos, inspect_primary_repo, short_prefix,
};
use crate::paths::{SandboxPaths, discover_workspace_root};
use crate::seed::{
    CheatSheetArgs, SeedArgs, VerifyArgs, finalize_and_verify, format_local_cmd, print_cheat_sheet,
    run_ingest_hook_flow, seed_database,
};

fn remove_if_exists(path: &std::path::Path, is_dir: bool) -> Result<()> {
    if !path.exists() {
        return Ok(());
    }
    if is_dir {
        fs::remove_dir_all(path).with_context(|| format!("remove dir {}", path.display()))?;
    } else {
        fs::remove_file(path).with_context(|| format!("remove file {}", path.display()))?;
    }
    Ok(())
}

fn run(cli: Cli) -> Result<ExitCode> {
    let workspace_root = discover_workspace_root()?;
    let paths = SandboxPaths::default_tmp();
    let profile = if cli.release { "release" } else { "debug" };
    let bins = ensure_binaries(&workspace_root, cli.release, cli.skip_build)?;

    if cli.reset {
        println!("Wiping {} (--reset) ...", paths.sandbox_dir.display());
        remove_if_exists(&paths.sandbox_dir, true)?;
    } else {
        // Always rebuild DB, bare hook repo, and push worktree cleanly so IDs stay deterministic.
        remove_if_exists(&paths.db_path, false)?;
        let wal = paths.sandbox_dir.join("lore.db-wal");
        let shm = paths.sandbox_dir.join("lore.db-shm");
        remove_if_exists(&wal, false)?;
        remove_if_exists(&shm, false)?;
        remove_if_exists(&paths.bare_dir, true)?;
        remove_if_exists(&paths.push_worktree_dir, true)?;
    }

    fs::create_dir_all(&paths.repos_dir)
        .with_context(|| format!("create {}", paths.repos_dir.display()))?;
    fs::create_dir_all(&paths.bare_dir)
        .with_context(|| format!("create {}", paths.bare_dir.display()))?;

    let mut is_offline = cli.offline;
    let pair = if is_offline {
        create_offline_repos(&paths.repos_dir)?
    } else {
        match (|| -> Result<_> {
            let (primary_name, primary_dir) =
                clone_or_reuse_repo(&paths.repos_dir, &cli.primary_repo)?;
            let (secondary_name, secondary_dir) =
                clone_or_reuse_repo(&paths.repos_dir, &cli.secondary_repo)?;
            Ok(git_fixtures::RepoPair {
                primary_name,
                primary_dir,
                secondary_name,
                secondary_dir,
            })
        })() {
            Ok(pair) => pair,
            Err(err) => {
                eprintln!(
                    "Online clone failed ({err:#}); falling back to offline synthetic repos."
                );
                is_offline = true;
                create_offline_repos(&paths.repos_dir)?
            }
        }
    };

    let inspection = inspect_primary_repo(&pair.primary_dir, is_offline)?;
    println!(
        "Seeding {} across '{}' ({}@{}) and '{}' ...",
        paths.db_path.display(),
        pair.primary_name,
        inspection.branch,
        inspection.short_sha,
        pair.secondary_name
    );

    let ids = seed_database(&SeedArgs {
        lored_bin: &bins.lored,
        db_path: &paths.db_path,
        primary_repo_name: &pair.primary_name,
        secondary_repo_name: &pair.secondary_name,
        secondary_repo_dir: &pair.secondary_dir,
        primary_slug: &cli.primary_repo,
        is_offline,
        inspection: &inspection,
    })?;

    println!("Pushing hook commits to bare repo and running lored ingest-hook ...");
    run_ingest_hook_flow(
        &paths,
        &bins.lored,
        &pair.primary_name,
        &pair.primary_dir,
        &inspection.branch,
        ids.deep_id,
        ids.hook_closed_id,
    )?;

    println!("Reopening deep thread and verifying FTS5 + commit_links ...");
    finalize_and_verify(&VerifyArgs {
        lored_bin: &bins.lored,
        db_path: &paths.db_path,
        primary_repo_name: &pair.primary_name,
        secondary_repo_name: &pair.secondary_name,
        ids: &ids,
        snippet_search_token: &inspection.snippet_search_token,
    })?;

    print_cheat_sheet(&CheatSheetArgs {
        paths: &paths,
        profile,
        lore_bin: &bins.lore,
        lored_bin: &bins.lored,
        user: &cli.user,
        primary_repo_name: &pair.primary_name,
        primary_repo_dir: &pair.primary_dir,
        secondary_repo_name: &pair.secondary_name,
        secondary_repo_dir: &pair.secondary_dir,
        snippet_search_token: &inspection.snippet_search_token,
        stale_sha_short: short_prefix(commit_sha_of(&inspection.stale_ref), 7),
        ids: &ids,
    });

    if cli.no_launch {
        return Ok(ExitCode::SUCCESS);
    }

    let local_cmd = format_local_cmd(&bins.lored, &paths.db_path, &cli.user);
    let env_map = clean_env_for_sandbox(&paths.config_path, &local_cmd);
    let status = Command::new(&bins.lore)
        .current_dir(&pair.primary_dir)
        .env_clear()
        .envs(env_map)
        .stdin(Stdio::inherit())
        .stdout(Stdio::inherit())
        .stderr(Stdio::inherit())
        .status()
        .with_context(|| format!("launch {}", bins.lore.display()))?;

    let code = status.code().unwrap_or(1);
    Ok(ExitCode::from(u8::try_from(code).unwrap_or(1)))
}

fn main() -> ExitCode {
    let cli = Cli::parse();
    match run(cli) {
        Ok(code) => code,
        Err(err) => {
            eprintln!("seed-sandbox: {err:#}");
            ExitCode::FAILURE
        }
    }
}
