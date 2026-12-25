use std::io::{IsTerminal, Write};
use std::process::ExitCode;

use anyhow::{Context, Result, bail};
use chrono::Utc;
use clap::Parser;
use lore_client::cli::{Cli, Command, DigestArgs, LsArgs, NewArgs};
use lore_client::config::load_transport_target;
use lore_client::editor::edit_body_in_editor;
use lore_client::format::{format_items_table, format_thread_markdown};
use lore_client::git::detect_git_context;
use lore_client::refs::{append_cli_refs, resolve_refs_for_body};
use lore_client::transport::{CreateItemParams, SshClient};
use lore_protocol::{
    ItemKind, ItemStatus, ListItemsFilter, format_digest, normalize_tag, normalize_tags,
    parse_duration_secs, parse_ref_spec, validate_repo_name,
};

fn connect_client() -> Result<SshClient> {
    let target = load_transport_target().context("failed to load lore configuration")?;
    SshClient::connect(&target).context("failed to connect to lored")
}

fn cmd_new(args: NewArgs) -> Result<()> {
    let title = args.title.trim();
    if title.is_empty() {
        bail!("item title cannot be empty");
    }

    let cwd = std::env::current_dir().context("failed to determine current working directory")?;
    let git_ctx = detect_git_context(&cwd);

    let repo = match &args.repo {
        Some(explicit) => validate_repo_name(explicit).context("invalid --repo value")?,
        None => match &git_ctx {
            Some(ctx) => ctx.repo_name.clone(),
            None => bail!("not inside a Git repository; specify --repo <name>"),
        },
    };

    let tags = normalize_tags(&args.tags).context("invalid tag")?;
    for raw_ref in &args.refs {
        parse_ref_spec(raw_ref).with_context(|| format!("invalid --ref '{raw_ref}'"))?;
    }

    let kind = if args.discussion {
        ItemKind::Discussion
    } else {
        ItemKind::Issue
    };

    // Only attach local branch/commit metadata when targeting the matching local repo.
    let (branch, commit_sha) = match &git_ctx {
        Some(ctx) if ctx.repo_name == repo => (ctx.branch.clone(), ctx.short_sha.clone()),
        _ => (None, None),
    };

    let (body, draft) = if args.edit {
        let (edited, draft) = edit_body_in_editor(&args.refs)?;
        (edited, Some(draft))
    } else {
        (String::new(), None)
    };

    let draft_path = draft.as_ref().map(|d| d.path().to_path_buf());
    let result: Result<_> = (|| {
        let full_body = append_cli_refs(&body, &args.refs)?;
        let resolved = resolve_refs_for_body(&full_body, &repo, git_ctx.as_ref())?;
        for warning in &resolved.warnings {
            eprintln!("{warning}");
        }

        let mut client = connect_client()?;
        let detail = client.create_item(CreateItemParams {
            repo: repo.clone(),
            kind,
            title: title.to_string(),
            body: full_body,
            branch,
            commit_sha,
            tags,
            code_refs: resolved.code_refs,
        })?;
        Ok(detail)
    })();

    let detail = match result {
        Ok(detail) => detail,
        Err(err) => {
            if let Some(path) = draft_path {
                return Err(err.context(format!("draft preserved at '{}'", path.display())));
            }
            return Err(err);
        }
    };

    if let Some(draft) = draft
        && let Err(err) = draft.cleanup_after_success()
    {
        eprintln!("warning: failed to remove draft file: {err}");
    }

    println!(
        "Created {} #{} in {}: {}",
        detail.item.kind, detail.item.id, detail.item.repo, detail.item.title
    );
    Ok(())
}

fn cmd_ls(args: LsArgs) -> Result<()> {
    let cwd = std::env::current_dir().context("failed to determine current working directory")?;
    let git_ctx = detect_git_context(&cwd);

    let repo = if args.all_repos {
        None
    } else if let Some(explicit) = args.repo {
        Some(validate_repo_name(&explicit).context("invalid --repo value")?)
    } else {
        git_ctx.map(|ctx| ctx.repo_name)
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

    let show_repo = repo.is_none();
    let filter = ListItemsFilter {
        repo,
        status,
        kind: args.kind,
        tag,
        search: args.search,
        limit: None,
    };

    let mut client = connect_client()?;
    let items = client.list_items(filter)?;
    let table = format_items_table(&items, show_repo, Utc::now());
    print!("{table}");
    Ok(())
}

fn cmd_digest(args: DigestArgs) -> Result<()> {
    let since_secs = parse_duration_secs(&args.since)
        .with_context(|| format!("invalid --since value '{}'", args.since))?;
    let repo = match args.repo {
        Some(raw) => Some(validate_repo_name(&raw).context("invalid --repo value")?),
        None => None,
    };

    let mut client = connect_client()?;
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
    match (cli.item_id, cli.command) {
        (None, None) => {
            if !std::io::stdout().is_terminal() || !std::io::stdin().is_terminal() {
                bail!(
                    "interactive TUI requires a terminal (TTY); use 'lore ls', 'lore new', 'lore <id>', or 'lore digest'"
                );
            }
            let target = load_transport_target().context("failed to load lore configuration")?;
            let cwd =
                std::env::current_dir().context("failed to determine current working directory")?;
            let git_ctx = detect_git_context(&cwd);
            lore_client::tui::run_tui(target, git_ctx, None)
        }
        (Some(id), None) => {
            if std::io::stdout().is_terminal() && std::io::stdin().is_terminal() {
                let target =
                    load_transport_target().context("failed to load lore configuration")?;
                let cwd = std::env::current_dir()
                    .context("failed to determine current working directory")?;
                let git_ctx = detect_git_context(&cwd);
                return lore_client::tui::run_tui(target, git_ctx, Some(id));
            }
            let mut client = connect_client()?;
            let detail = client.get_item(id)?;
            let md = format_thread_markdown(&detail);
            print!("{md}");
            Ok(())
        }
        (None, Some(Command::New(args))) => cmd_new(args),
        (None, Some(Command::Ls(args))) => cmd_ls(args),
        (None, Some(Command::Digest(args))) => cmd_digest(args),
        (Some(_), Some(_)) => unreachable!("clap enforces args_conflicts_with_subcommands"),
    }
}

fn main() -> ExitCode {
    let cli = Cli::parse();
    if let Err(err) = run(cli) {
        eprintln!("lore: {err:#}");
        return ExitCode::FAILURE;
    }
    ExitCode::SUCCESS
}
