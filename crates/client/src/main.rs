use std::io::{IsTerminal, Write};
use std::process::ExitCode;

use anyhow::{Context, Result, bail};
use chrono::Utc;
use lore_client::cli::{Cli, Command, DigestArgs, LsArgs, NewArgs};
use lore_client::config::{
    ResolvedTransport, TransportTarget, effective_allowed_origin_hosts,
    load_transport_target_with_source, load_tui_timing,
};
use lore_client::editor::{edit_body_in_editor, resolve_editor_with_source};
use lore_client::format::{format_items_table, format_thread_markdown};
use lore_client::git::{
    DetectedGitContext, detect_git_context_verbose, filter_detected_git_context,
    resolve_candidate_origin_hosts,
};
use lore_client::refs::{append_cli_refs, resolve_refs_for_body_with_log};
use lore_client::transport::{CreateItemParams, SshClient};
use lore_client::tui::TuiOriginPolicy;
use lore_client::verbose::{LogKind, VerboseLogEntry, VerboseSink, emit_log, stderr_sink};
use lore_protocol::{
    ItemKind, ItemStatus, ListItemsFilter, format_digest, normalize_tag, normalize_tags,
    parse_duration_secs, parse_ref_spec, validate_repo_name,
};

fn startup_verbose_logs(
    resolved: &ResolvedTransport,
    detected_git: Option<&DetectedGitContext>,
) -> Vec<VerboseLogEntry> {
    let config_msg = resolved.describe_config_log();
    let git_msg = match detected_git {
        Some(det) => format!("git: {}", det.summary_line()),
        None => "git: none (All Repos)".to_string(),
    };
    vec![
        VerboseLogEntry::now(LogKind::Info, config_msg),
        VerboseLogEntry::now(LogKind::Info, git_msg),
    ]
}

fn emit_startup_logs(
    sink: Option<&VerboseSink>,
    resolved: &ResolvedTransport,
    detected_git: Option<&DetectedGitContext>,
) {
    if let Some(sink) = sink {
        for entry in startup_verbose_logs(resolved, detected_git) {
            sink(entry);
        }
    }
}

fn connect_with_resolved(
    resolved: &ResolvedTransport,
    sink: Option<VerboseSink>,
) -> Result<SshClient> {
    SshClient::connect_with_timeout_and_sink(&resolved.target, resolved.timeout, sink)
        .context("failed to connect to lored")
}

fn cmd_new(args: NewArgs, verbose: bool) -> Result<()> {
    let sink = verbose.then(stderr_sink);
    let title = args.title.trim();
    if title.is_empty() {
        bail!("item title cannot be empty");
    }

    let cwd = std::env::current_dir().context("failed to determine current working directory")?;
    let detected_git = detect_git_context_verbose(&cwd);
    let explicit_repo = args
        .repo
        .as_deref()
        .map(validate_repo_name)
        .transpose()
        .context("invalid --repo value")?;

    if explicit_repo.is_none() && detected_git.is_none() {
        bail!("not inside a Git repository; specify --repo <name>");
    }

    let tags = normalize_tags(&args.tags).context("invalid tag")?;
    for raw_ref in &args.refs {
        parse_ref_spec(raw_ref).with_context(|| format!("invalid --ref '{raw_ref}'"))?;
    }

    let kind = if args.discussion {
        ItemKind::Discussion
    } else {
        ItemKind::Issue
    };

    let (body, draft) = if args.edit {
        if sink.is_some() {
            match resolve_editor_with_source() {
                Ok(ed) => emit_log(sink.as_ref(), LogKind::Info, || {
                    format!(
                        "editor: {} ({}) -> new item body",
                        ed.display(),
                        ed.source.label()
                    )
                }),
                Err(err) => emit_log(sink.as_ref(), LogKind::Error, || format!("editor: {err}")),
            }
        }
        let (edited, draft) = edit_body_in_editor(&args.refs)?;
        emit_log(sink.as_ref(), LogKind::Info, || {
            format!("editor: exited ok ('{}')", draft.path().display())
        });
        (edited, Some(draft))
    } else {
        (String::new(), None)
    };

    let draft_path = draft.as_ref().map(|d| d.path().to_path_buf());
    let result: Result<_> = (|| {
        let resolved =
            load_transport_target_with_source().context("failed to load lore configuration")?;
        emit_startup_logs(sink.as_ref(), &resolved, detected_git.as_ref());
        let mut client = connect_with_resolved(&resolved, sink.clone())?;

        let (effective_hosts, policy_source) = effective_allowed_origin_hosts(
            client.allowed_origin_hosts(),
            &resolved.allowed_origin_hosts,
        );
        let (filtered_git, ignored_repo) = filter_detected_git_context(
            detected_git,
            effective_hosts,
            policy_source,
            resolved.target.ssh_config_path(),
        );
        if let Some(ignored) = &ignored_repo {
            emit_log(sink.as_ref(), LogKind::Info, || {
                format!("git: {}", ignored.format_ignored_log())
            });
        }
        let git_ctx = filtered_git.as_ref().map(|d| &d.context);

        let repo = match explicit_repo {
            Some(explicit) => explicit,
            None => match git_ctx {
                Some(ctx) => ctx.repo_name.clone(),
                None => match ignored_repo {
                    Some(ignored) => bail!("{}", ignored.format_new_error()),
                    None => bail!("not inside a Git repository; specify --repo <name>"),
                },
            },
        };

        // Only attach local branch/commit metadata when targeting the matching allowed local repo.
        let (branch, commit_sha) = match git_ctx {
            Some(ctx) if ctx.repo_name == repo => (ctx.branch.clone(), ctx.short_sha.clone()),
            _ => (None, None),
        };

        let full_body = append_cli_refs(&body, &args.refs)?;
        let resolved_refs =
            resolve_refs_for_body_with_log(&full_body, &repo, git_ctx, sink.as_ref())?;
        for warning in &resolved_refs.warnings {
            eprintln!("{warning}");
        }

        let detail = client.create_item(CreateItemParams {
            repo: repo.clone(),
            kind,
            title: title.to_string(),
            body: full_body,
            branch,
            commit_sha,
            tags,
            code_refs: resolved_refs.code_refs,
        })?;
        Ok(detail)
    })();

    let detail = match result {
        Ok(detail) => detail,
        Err(err) => {
            if let Some(path) = draft_path {
                emit_log(sink.as_ref(), LogKind::Warning, || {
                    format!("draft: preserved at '{}'", path.display())
                });
                return Err(err.context(format!("draft preserved at '{}'", path.display())));
            }
            return Err(err);
        }
    };

    if let Some(draft) = draft {
        let path = draft.path().to_path_buf();
        match draft.cleanup_after_success() {
            Ok(()) => emit_log(sink.as_ref(), LogKind::Info, || {
                format!("draft: removed temp file '{}' after submit", path.display())
            }),
            Err(err) => eprintln!("warning: failed to remove draft file: {err}"),
        }
    }

    println!(
        "Created {} #{} in {}: {}",
        detail.item.kind, detail.item.id, detail.item.repo, detail.item.title
    );
    Ok(())
}

fn cmd_ls(args: LsArgs, verbose: bool) -> Result<()> {
    let sink = verbose.then(stderr_sink);
    let cwd = std::env::current_dir().context("failed to determine current working directory")?;
    let detected_git = detect_git_context_verbose(&cwd);

    let explicit_repo = match args.repo {
        Some(explicit) => Some(validate_repo_name(&explicit).context("invalid --repo value")?),
        None => None,
    };

    let status = if args.all_status {
        None
    } else if args.closed {
        Some(ItemStatus::Closed)
    } else {
        Some(ItemStatus::Open)
    };

    let tag = match args.tag {
        Some(raw) => Some(normalize_tag(&raw).context("invalid --tag value")?),
        None => None,
    };

    let resolved =
        load_transport_target_with_source().context("failed to load lore configuration")?;
    emit_startup_logs(sink.as_ref(), &resolved, detected_git.as_ref());
    let mut client = connect_with_resolved(&resolved, sink.clone())?;

    let repo = if args.all_repos {
        None
    } else if let Some(explicit) = explicit_repo {
        Some(explicit)
    } else {
        let (effective_hosts, policy_source) = effective_allowed_origin_hosts(
            client.allowed_origin_hosts(),
            &resolved.allowed_origin_hosts,
        );
        let (filtered_git, ignored_repo) = filter_detected_git_context(
            detected_git,
            effective_hosts,
            policy_source,
            resolved.target.ssh_config_path(),
        );
        if let Some(ignored) = &ignored_repo {
            emit_log(sink.as_ref(), LogKind::Info, || {
                format!("git: {}", ignored.format_ignored_log())
            });
        }
        filtered_git.map(|d| d.context.repo_name)
    };

    let show_repo = repo.is_none();
    let filter = ListItemsFilter {
        repo,
        status,
        kind: args.kind,
        tag,
        search: args.search,
        limit: None,
    };

    let items = client.list_items(filter)?;
    let table = format_items_table(&items, show_repo, Utc::now());
    print!("{table}");
    Ok(())
}

fn cmd_digest(args: DigestArgs, verbose: bool) -> Result<()> {
    let sink = verbose.then(stderr_sink);
    let since_secs = parse_duration_secs(&args.since)
        .with_context(|| format!("invalid --since value '{}'", args.since))?;
    let repo = match args.repo {
        Some(raw) => Some(validate_repo_name(&raw).context("invalid --repo value")?),
        None => None,
    };

    let resolved =
        load_transport_target_with_source().context("failed to load lore configuration")?;
    let detected_git = if verbose {
        std::env::current_dir()
            .ok()
            .and_then(|cwd| detect_git_context_verbose(&cwd))
    } else {
        None
    };
    emit_startup_logs(sink.as_ref(), &resolved, detected_git.as_ref());
    let mut client = connect_with_resolved(&resolved, sink)?;
    let report = client.digest(since_secs, repo)?;
    let formatted = format_digest(&report, args.format);
    if !formatted.is_empty() {
        let mut stdout = std::io::stdout().lock();
        stdout
            .write_all(formatted.as_bytes())
            .context("failed to write digest to stdout")?;
        stdout.flush().context("failed to flush stdout")?;
    }
    Ok(())
}

fn run(cli: Cli) -> Result<()> {
    let verbose = cli.verbose;
    match (cli.item_id, cli.command) {
        (None, None) => {
            if !std::io::stdout().is_terminal() || !std::io::stdin().is_terminal() {
                bail!(
                    "interactive TUI requires a terminal (TTY); use 'lore ls', 'lore new', 'lore <id>', or 'lore digest'"
                );
            }
            let resolved =
                load_transport_target_with_source().context("failed to load lore configuration")?;
            let cwd =
                std::env::current_dir().context("failed to determine current working directory")?;
            let detected_git = detect_git_context_verbose(&cwd);
            let initial_logs = if verbose {
                startup_verbose_logs(&resolved, detected_git.as_ref())
            } else {
                Vec::new()
            };
            let (origin_host, canonical_origin_host) = match &detected_git {
                Some(det) => resolve_candidate_origin_hosts(
                    det.origin_url.as_deref(),
                    resolved.target.ssh_config_path(),
                ),
                None => (None, None),
            };
            let origin_policy = TuiOriginPolicy {
                origin_host,
                canonical_origin_host,
                client_allowed_origin_hosts: resolved.allowed_origin_hosts,
            };
            let timing = load_tui_timing(matches!(
                resolved.target,
                TransportTarget::LocalCommand { .. }
            ))
            .context("failed to load TUI timing configuration")?;
            let git_ctx = detected_git.map(|d| d.context);
            lore_client::tui::run_tui(
                resolved.target,
                resolved.timeout,
                timing,
                git_ctx,
                None,
                verbose,
                initial_logs,
                origin_policy,
            )
        }
        (Some(id), None) => {
            let resolved =
                load_transport_target_with_source().context("failed to load lore configuration")?;
            let cwd =
                std::env::current_dir().context("failed to determine current working directory")?;
            let detected_git = detect_git_context_verbose(&cwd);
            if std::io::stdout().is_terminal() && std::io::stdin().is_terminal() {
                let initial_logs = if verbose {
                    startup_verbose_logs(&resolved, detected_git.as_ref())
                } else {
                    Vec::new()
                };
                let (origin_host, canonical_origin_host) = match &detected_git {
                    Some(det) => resolve_candidate_origin_hosts(
                        det.origin_url.as_deref(),
                        resolved.target.ssh_config_path(),
                    ),
                    None => (None, None),
                };
                let origin_policy = TuiOriginPolicy {
                    origin_host,
                    canonical_origin_host,
                    client_allowed_origin_hosts: resolved.allowed_origin_hosts,
                };
                let timing = load_tui_timing(matches!(
                    resolved.target,
                    TransportTarget::LocalCommand { .. }
                ))
                .context("failed to load TUI timing configuration")?;
                let git_ctx = detected_git.map(|d| d.context);
                return lore_client::tui::run_tui(
                    resolved.target,
                    resolved.timeout,
                    timing,
                    git_ctx,
                    Some(id),
                    verbose,
                    initial_logs,
                    origin_policy,
                );
            }
            let sink = verbose.then(stderr_sink);
            emit_startup_logs(sink.as_ref(), &resolved, detected_git.as_ref());
            let mut client = connect_with_resolved(&resolved, sink)?;
            let detail = client.get_item(id)?;
            let md = format_thread_markdown(&detail);
            print!("{md}");
            Ok(())
        }
        (None, Some(Command::New(args))) => cmd_new(args, verbose),
        (None, Some(Command::Ls(args))) => cmd_ls(args, verbose),
        (None, Some(Command::Digest(args))) => cmd_digest(args, verbose),
        (Some(_), Some(_)) => bail!("cannot specify both an item ID and a subcommand"),
    }
}

fn main() -> ExitCode {
    let cli = Cli::parse_validated();
    if let Err(err) = run(cli) {
        eprintln!("lore: {err:#}");
        return ExitCode::FAILURE;
    }
    ExitCode::SUCCESS
}
