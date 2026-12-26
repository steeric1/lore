use std::io::BufRead;

use lore_protocol::{HookIngestStats, parse_post_receive_lines};

use crate::cli::Cli;
use crate::config::resolve_hook_config;
use crate::git::{batch_commits, collect_commits_for_updates};
use crate::transport::send_push_batches;

/// Outcome of executing one `lore-hook` invocation.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct HookRunReport {
    pub stats: HookIngestStats,
    pub warnings: Vec<String>,
    pub skipped_transport: bool,
}

/// Executes the full `post-receive` forwarding pipeline.
///
/// When a push yields zero new commits (e.g., empty input, branch deletion, no-op update, or
/// branch pointing at an already-reachable commit), returns early with `skipped_transport = true`
/// without spawning SSH or `LORE_HOOK_LOCAL_CMD`.
pub fn run_hook<R: BufRead>(
    cli: &Cli,
    env_local_cmd: Option<&str>,
    stdin: R,
) -> Result<HookRunReport, String> {
    let cfg = resolve_hook_config(cli, env_local_cmd).map_err(|err| err.to_string())?;
    let (updates, mut warnings) =
        parse_post_receive_lines(stdin).map_err(|err| format!("failed to read stdin: {err}"))?;

    if updates.is_empty() {
        return Ok(HookRunReport {
            stats: HookIngestStats::default(),
            warnings,
            skipped_transport: true,
        });
    }

    let (commits, walk_warnings) =
        collect_commits_for_updates(&cfg.git_dir, &updates, cfg.max_commits);
    warnings.extend(walk_warnings);

    if commits.is_empty() {
        return Ok(HookRunReport {
            stats: HookIngestStats::default(),
            warnings,
            skipped_transport: true,
        });
    }

    let batches = batch_commits(&cfg.repo, commits);
    let stats = send_push_batches(cfg.target.to_command(), &batches, cfg.timeout)
        .map_err(|err| err.to_string())?;

    Ok(HookRunReport {
        stats,
        warnings,
        skipped_transport: false,
    })
}
