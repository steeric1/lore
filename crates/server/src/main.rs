use std::io::{BufWriter, Write};
use std::path::{Path, PathBuf};
use std::process::ExitCode;

use anyhow::{Context, Result, anyhow, bail};
use clap::{ArgGroup, Args, Parser, Subcommand};
use lore_protocol::{DigestFormat, format_digest, parse_duration_secs, validate_repo_name};
use lore_server::db::{Store, compute_since_utc};
use lore_server::hook::{HookReport, IngestPushConfig, run_ingest_hook, run_ingest_push_session};
use lore_server::server::{ServerConfig, load_allowed_origin_hosts, run_session};
use lore_server::setup::authorized_keys::{
    AddDevKeyOptions, AddHookKeyOptions, KeyRemoveSelector, RemoveKeyOptions, SshOptionsMode,
    add_dev_key, add_hook_key, list_keys, read_pubkey_input, remove_keys,
    resolve_authorized_keys_path,
};
use lore_server::setup::doctor::{DoctorOptions, run_doctor};
use lore_server::setup::hook_install::{
    HookInstallOptions, HookUninstallOptions, install_hooks, resolve_target_repos, uninstall_hooks,
};

#[derive(Debug, Parser)]
#[command(name = "lored", version, about = "NDJSON server for lore")]
struct Cli {
    /// Path to the SQLite database file.
    #[arg(long, env = "LORE_DB", default_value = "lore.db", global = true)]
    db: PathBuf,

    /// Authenticated user identity for `serve` (defaults to $USER).
    #[arg(long)]
    user: Option<String>,

    /// Directory containing bare Git repositories (`<repo>.git`) for fallback @ref resolution.
    #[arg(long, env = "LORE_REPOS_DIR", global = true)]
    repos_dir: Option<PathBuf>,

    /// Optional path to `lored.toml` for `serve` or `doctor` (defaults to `<db_dir>/lored.toml` if present; also reads LORE_SERVER_CONFIG).
    #[arg(long)]
    config: Option<PathBuf>,

    /// Allowed Git origin hosts advertised to clients in `hello_ok` for `serve` (repeatable or comma-separated; pass "" to clear `lored.toml`; also reads LORE_ALLOWED_ORIGIN_HOSTS).
    #[arg(long, value_delimiter = ',', action = clap::ArgAction::Append)]
    allowed_origin_hosts: Option<Vec<String>>,

    #[command(subcommand)]
    command: Option<Command>,
}

#[derive(Debug, Subcommand)]
enum Command {
    /// Run the NDJSON server loop over stdin/stdout (default).
    Serve {
        /// Authenticated user identity (defaults to $USER).
        #[arg(long)]
        user: Option<String>,
        /// Optional path to `lored.toml` (defaults to `<db_dir>/lored.toml` if present; also reads LORE_SERVER_CONFIG).
        #[arg(long)]
        config: Option<PathBuf>,
        /// Allowed Git origin hosts advertised to clients in `hello_ok` (repeatable or comma-separated; pass "" to clear `lored.toml`; also reads LORE_ALLOWED_ORIGIN_HOSTS).
        #[arg(long, value_delimiter = ',', action = clap::ArgAction::Append)]
        allowed_origin_hosts: Option<Vec<String>>,
    },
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
    /// Ingest Git post-receive refs from stdin and record commit links.
    IngestHook {
        /// Repository name matching lore items.repo.
        #[arg(long)]
        repo: String,
        /// Path to the bare Git repository directory.
        #[arg(long)]
        git_dir: PathBuf,
    },
    /// Ingest remote Git push batches over NDJSON stdin/stdout (for forced SSH commands).
    IngestPush {
        /// Optional repository name allow-list (rejects pushes for any other repo).
        #[arg(long)]
        repo: Option<String>,
    },
    /// Manage Lore-managed OpenSSH authorized_keys forced-command entries.
    Key(KeyArgs),
    /// Install or uninstall Lore-managed bare-repo post-receive hooks.
    Hook(HookArgs),
    /// Run read-only diagnostics on the Lore VPS environment.
    Doctor(DoctorArgs),
}

#[derive(Debug, Args)]
struct KeyArgs {
    #[command(subcommand)]
    command: KeyCommand,
}

#[derive(Debug, Subcommand)]
enum KeyCommand {
    /// Add a forced-command entry for a developer SSH public key.
    #[command(group = ArgGroup::new("pubkey_source").required(true).multiple(false))]
    AddDev {
        /// Developer username embedded in `--user` (required; never inherits $USER).
        #[arg(long)]
        user: String,
        /// Path to the OpenSSH public key (.pub) file.
        #[arg(long, group = "pubkey_source")]
        pubkey: Option<PathBuf>,
        /// Read the OpenSSH public key from stdin.
        #[arg(long, group = "pubkey_source")]
        pubkey_stdin: bool,
        /// Optional device/key label (allows multiple keys per developer).
        #[arg(long)]
        label: Option<String>,
        /// Target authorized_keys file (defaults to $HOME/.ssh/authorized_keys).
        #[arg(long, env = "LORE_AUTHORIZED_KEYS")]
        authorized_keys: Option<PathBuf>,
        /// Absolute path to the lored binary (defaults to current executable).
        #[arg(long)]
        lored_bin: Option<PathBuf>,
        /// Emit explicit legacy OpenSSH restriction options instead of `restrict`.
        #[arg(long)]
        legacy_ssh_options: bool,
        /// Preview planned file paths, permissions, and diffs without modifying disk.
        #[arg(long)]
        dry_run: bool,
    },
    /// Add a forced-command entry for a split-VPS `lore-hook` deploy key (`lored ingest-push`).
    #[command(group = ArgGroup::new("pubkey_source").required(true).multiple(false))]
    AddHook {
        /// Unique label identifying this deploy key (e.g. git-vps, git-vps-dev1).
        #[arg(long)]
        label: String,
        /// Path to the OpenSSH public key (.pub) file.
        #[arg(long, group = "pubkey_source")]
        pubkey: Option<PathBuf>,
        /// Read the OpenSSH public key from stdin.
        #[arg(long, group = "pubkey_source")]
        pubkey_stdin: bool,
        /// Optional repository name allow-list (`lored ingest-push --repo <NAME>`).
        #[arg(long)]
        repo: Option<String>,
        /// Target authorized_keys file (defaults to $HOME/.ssh/authorized_keys).
        #[arg(long, env = "LORE_AUTHORIZED_KEYS")]
        authorized_keys: Option<PathBuf>,
        /// Absolute path to the lored binary (defaults to current executable).
        #[arg(long)]
        lored_bin: Option<PathBuf>,
        /// Emit explicit legacy OpenSSH restriction options instead of `restrict`.
        #[arg(long)]
        legacy_ssh_options: bool,
        /// Preview planned file paths, permissions, and diffs without modifying disk.
        #[arg(long)]
        dry_run: bool,
    },
    /// Surgically remove matching Lore-managed entry/entries from authorized_keys.
    #[command(group = ArgGroup::new("selector").required(true).multiple(false))]
    Remove {
        /// Remove developer key(s) belonging to this username.
        #[arg(long, group = "selector")]
        dev: Option<String>,
        /// Narrow `--dev` removal to a single labeled key.
        #[arg(long, requires = "dev", conflicts_with = "all")]
        label: Option<String>,
        /// Remove all Lore-managed keys for `--dev` when multiple exist.
        #[arg(long, requires = "dev", conflicts_with = "label")]
        all: bool,
        /// Remove a specific hook deploy key by label.
        #[arg(long, group = "selector")]
        hook: Option<String>,
        /// Remove the Lore-managed entry matching this public key file.
        #[arg(long, group = "selector")]
        pubkey: Option<PathBuf>,
        /// Remove the Lore-managed entry matching a public key read from stdin.
        #[arg(long, group = "selector")]
        pubkey_stdin: bool,
        /// Target authorized_keys file (defaults to $HOME/.ssh/authorized_keys).
        #[arg(long, env = "LORE_AUTHORIZED_KEYS")]
        authorized_keys: Option<PathBuf>,
        /// Preview planned removals without modifying disk.
        #[arg(long)]
        dry_run: bool,
    },
    /// List Lore-managed and unmanaged entries in authorized_keys.
    List {
        /// Target authorized_keys file (defaults to $HOME/.ssh/authorized_keys).
        #[arg(long, env = "LORE_AUTHORIZED_KEYS")]
        authorized_keys: Option<PathBuf>,
    },
}

#[derive(Debug, Args)]
struct HookArgs {
    #[command(subcommand)]
    command: HookCommand,
}

#[derive(Debug, Subcommand)]
enum HookCommand {
    /// Install executable Lore-managed `hooks/post-receive` script(s).
    Install {
        /// One or more bare Git repository paths (e.g. /srv/git/billing.git).
        #[arg(conflicts_with = "all")]
        repo_paths: Vec<PathBuf>,
        /// Discover all bare *.git repositories inside `--repos-dir`.
        #[arg(long, conflicts_with = "repo_paths")]
        all: bool,
        /// Optional fixed repository name (only allowed with a single repo path).
        #[arg(long)]
        repo: Option<String>,
        /// Absolute path to the lored binary (defaults to current executable).
        #[arg(long)]
        lored_bin: Option<PathBuf>,
        /// Explicitly allow replacing a custom or hand-edited hook.
        #[arg(long)]
        force: bool,
        /// Preview target paths, permissions, and diffs without modifying disk.
        #[arg(long)]
        dry_run: bool,
    },
    /// Surgically remove Lore-managed `hooks/post-receive` script(s).
    Uninstall {
        /// One or more bare Git repository paths.
        #[arg(conflicts_with = "all")]
        repo_paths: Vec<PathBuf>,
        /// Discover all bare *.git repositories inside `--repos-dir`.
        #[arg(long, conflicts_with = "repo_paths")]
        all: bool,
        /// Explicitly allow removing a non-Lore or hand-edited hook.
        #[arg(long)]
        force: bool,
        /// Preview planned removals without modifying disk.
        #[arg(long)]
        dry_run: bool,
    },
}

#[derive(Debug, Args)]
struct DoctorArgs {
    /// Optional authorized_keys file to inspect for permissions and entry sanity.
    #[arg(long, env = "LORE_AUTHORIZED_KEYS")]
    authorized_keys: Option<PathBuf>,
    /// Optional path to `lored.toml` to validate (defaults to `<db_dir>/lored.toml` if present; also reads LORE_SERVER_CONFIG).
    #[arg(long)]
    config: Option<PathBuf>,
}

fn env_server_config() -> Option<PathBuf> {
    std::env::var_os("LORE_SERVER_CONFIG")
        .filter(|v| !v.is_empty())
        .map(PathBuf::from)
}

fn env_allowed_origin_hosts() -> Option<Vec<String>> {
    std::env::var("LORE_ALLOWED_ORIGIN_HOSTS")
        .ok()
        .map(|raw| raw.split(',').map(str::to_string).collect())
}

fn execute_ingest_hook(db_path: &Path, repo: &str, git_dir: &Path) -> Result<HookReport> {
    let mut store = Store::open(db_path)
        .with_context(|| format!("failed to open database at '{}'", db_path.display()))?;
    let stdin = std::io::stdin().lock();
    run_ingest_hook(&mut store, repo, git_dir, stdin).context("failed to ingest post-receive hook")
}

fn write_stdout_text(text: &str) -> Result<()> {
    let mut stdout = std::io::stdout().lock();
    stdout
        .write_all(text.as_bytes())
        .context("failed to write output to stdout")?;
    stdout.flush().context("failed to flush stdout")
}

fn run(cli: Cli) -> Result<ExitCode> {
    let command = cli.command.unwrap_or(Command::Serve {
        user: None,
        config: None,
        allowed_origin_hosts: None,
    });
    if cli.user.is_some() && !matches!(command, Command::Serve { .. }) {
        bail!(
            "--user before a subcommand only applies to 'serve'; pass --user after 'key add-dev'"
        );
    }
    if cli.allowed_origin_hosts.is_some() && !matches!(command, Command::Serve { .. }) {
        bail!("--allowed-origin-hosts only applies to 'serve'");
    }
    if cli.config.is_some() && !matches!(command, Command::Serve { .. } | Command::Doctor(_)) {
        bail!("--config only applies to 'serve' and 'doctor'");
    }

    match command {
        Command::Serve {
            user: serve_user,
            config: serve_config,
            allowed_origin_hosts: serve_hosts,
        } => {
            let user = serve_user
                .or(cli.user)
                .or_else(|| std::env::var("USER").ok())
                .map(|u| u.trim().to_string())
                .filter(|u| !u.is_empty());
            let Some(user) = user else {
                bail!("user identity must be provided via --user or $USER");
            };

            let explicit_config = serve_config.or(cli.config).or_else(env_server_config);
            let cli_hosts = serve_hosts
                .or(cli.allowed_origin_hosts)
                .or_else(env_allowed_origin_hosts);
            let allowed_origin_hosts = load_allowed_origin_hosts(
                &cli.db,
                explicit_config.as_deref(),
                cli_hosts.as_deref(),
            )?;
            let mut store = Store::open(&cli.db)
                .with_context(|| format!("failed to open database at '{}'", cli.db.display()))?;
            let config = ServerConfig {
                user,
                repos_dir: cli.repos_dir,
                allowed_origin_hosts,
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
                write_stdout_text(&formatted)?;
            }
        }
        Command::IngestHook { repo, git_dir } => {
            // Hard Invariant #8: never block git push; log warnings to stderr and exit 0.
            match execute_ingest_hook(&cli.db, &repo, &git_dir) {
                Ok(report) => {
                    for warning in report.warnings {
                        eprintln!("lored ingest-hook: warning: {warning}");
                    }
                }
                Err(err) => {
                    eprintln!("lored ingest-hook: warning: {err:#}");
                }
            }
        }
        Command::IngestPush { repo } => {
            let allowed_repo = repo
                .as_deref()
                .map(validate_repo_name)
                .transpose()
                .context("invalid --repo value")?;
            let mut store = Store::open(&cli.db)
                .with_context(|| format!("failed to open database at '{}'", cli.db.display()))?;
            let config = IngestPushConfig { allowed_repo };
            let stdin = std::io::stdin().lock();
            let stdout = BufWriter::new(std::io::stdout().lock());
            run_ingest_push_session(stdin, stdout, &mut store, &config)
                .context("NDJSON ingest-push session failed")?;
        }
        Command::Key(key_args) => {
            let output = match key_args.command {
                KeyCommand::AddDev {
                    user,
                    pubkey,
                    pubkey_stdin,
                    label,
                    authorized_keys,
                    lored_bin,
                    legacy_ssh_options,
                    dry_run,
                } => {
                    let ak = resolve_authorized_keys_path(authorized_keys.as_deref())
                        .map_err(|e| anyhow!(e))?;
                    let pk = read_pubkey_input(pubkey.as_deref(), pubkey_stdin)
                        .map_err(|e| anyhow!(e))?;
                    let ssh_options = if legacy_ssh_options {
                        SshOptionsMode::Legacy
                    } else {
                        SshOptionsMode::Modern
                    };
                    add_dev_key(&AddDevKeyOptions {
                        authorized_keys: ak,
                        db_path: cli.db,
                        repos_dir: cli.repos_dir,
                        lored_bin,
                        user,
                        label,
                        pubkey: pk,
                        ssh_options,
                        dry_run,
                    })
                    .map_err(|e| anyhow!(e))?
                }
                KeyCommand::AddHook {
                    label,
                    pubkey,
                    pubkey_stdin,
                    repo,
                    authorized_keys,
                    lored_bin,
                    legacy_ssh_options,
                    dry_run,
                } => {
                    let ak = resolve_authorized_keys_path(authorized_keys.as_deref())
                        .map_err(|e| anyhow!(e))?;
                    let pk = read_pubkey_input(pubkey.as_deref(), pubkey_stdin)
                        .map_err(|e| anyhow!(e))?;
                    let ssh_options = if legacy_ssh_options {
                        SshOptionsMode::Legacy
                    } else {
                        SshOptionsMode::Modern
                    };
                    add_hook_key(&AddHookKeyOptions {
                        authorized_keys: ak,
                        db_path: cli.db,
                        lored_bin,
                        label,
                        repo,
                        pubkey: pk,
                        ssh_options,
                        dry_run,
                    })
                    .map_err(|e| anyhow!(e))?
                }
                KeyCommand::Remove {
                    dev,
                    label,
                    all,
                    hook,
                    pubkey,
                    pubkey_stdin,
                    authorized_keys,
                    dry_run,
                } => {
                    let ak = resolve_authorized_keys_path(authorized_keys.as_deref())
                        .map_err(|e| anyhow!(e))?;
                    let selector = if let Some(user) = dev {
                        KeyRemoveSelector::Dev { user, label, all }
                    } else if let Some(lbl) = hook {
                        KeyRemoveSelector::Hook { label: lbl }
                    } else {
                        let pk = read_pubkey_input(pubkey.as_deref(), pubkey_stdin)
                            .map_err(|e| anyhow!(e))?;
                        KeyRemoveSelector::PubKey(pk)
                    };
                    remove_keys(&RemoveKeyOptions {
                        authorized_keys: ak,
                        selector,
                        dry_run,
                    })
                    .map_err(|e| anyhow!(e))?
                }
                KeyCommand::List { authorized_keys } => {
                    let ak = resolve_authorized_keys_path(authorized_keys.as_deref())
                        .map_err(|e| anyhow!(e))?;
                    list_keys(&ak).map_err(|e| anyhow!(e))?
                }
            };
            write_stdout_text(&output)?;
        }
        Command::Hook(hook_args) => {
            let output = match hook_args.command {
                HookCommand::Install {
                    repo_paths,
                    all,
                    repo,
                    lored_bin,
                    force,
                    dry_run,
                } => {
                    let targets = resolve_target_repos(&repo_paths, all, cli.repos_dir.as_deref())
                        .map_err(|e| anyhow!(e))?;
                    install_hooks(&HookInstallOptions {
                        repo_paths: targets,
                        db_path: cli.db,
                        lored_bin,
                        pinned_repo: repo,
                        force,
                        dry_run,
                    })
                    .map_err(|e| anyhow!(e))?
                }
                HookCommand::Uninstall {
                    repo_paths,
                    all,
                    force,
                    dry_run,
                } => {
                    let targets = resolve_target_repos(&repo_paths, all, cli.repos_dir.as_deref())
                        .map_err(|e| anyhow!(e))?;
                    uninstall_hooks(&HookUninstallOptions {
                        repo_paths: targets,
                        force,
                        dry_run,
                    })
                    .map_err(|e| anyhow!(e))?
                }
            };
            write_stdout_text(&output)?;
        }
        Command::Doctor(doctor_args) => {
            let explicit_config = doctor_args.config.or(cli.config).or_else(env_server_config);
            let report = run_doctor(&DoctorOptions {
                db: cli.db,
                repos_dir: cli.repos_dir,
                authorized_keys: doctor_args.authorized_keys,
                config: explicit_config,
            });
            write_stdout_text(&report.format_report())?;
            if report.has_failures() {
                return Ok(ExitCode::FAILURE);
            }
        }
    }

    Ok(ExitCode::SUCCESS)
}

fn main() -> ExitCode {
    let cli = Cli::parse();
    match run(cli) {
        Ok(code) => code,
        Err(err) => {
            eprintln!("lored: {err:#}");
            ExitCode::FAILURE
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cli_parses_empty_allowed_origin_hosts_distinct_from_omitted() {
        let omitted = Cli::try_parse_from(["lored", "--user", "alice"]).unwrap();
        assert_eq!(omitted.allowed_origin_hosts, None);

        let cleared =
            Cli::try_parse_from(["lored", "--user", "alice", "--allowed-origin-hosts", ""])
                .unwrap();
        assert_eq!(cleared.allowed_origin_hosts, Some(vec![String::new()]));

        let explicit_serve = Cli::try_parse_from([
            "lored",
            "serve",
            "--config",
            "/tmp/lored.toml",
            "--allowed-origin-hosts",
            "a.example,b.example",
            "--allowed-origin-hosts",
            "c.example",
        ])
        .unwrap();
        match explicit_serve.command {
            Some(Command::Serve {
                config,
                allowed_origin_hosts,
                ..
            }) => {
                assert_eq!(config, Some(PathBuf::from("/tmp/lored.toml")));
                assert_eq!(
                    allowed_origin_hosts,
                    Some(vec![
                        "a.example".to_string(),
                        "b.example".to_string(),
                        "c.example".to_string(),
                    ])
                );
            }
            other => panic!("expected Serve, got {other:?}"),
        }
    }

    #[test]
    fn cli_accepts_config_on_doctor_before_or_after_subcommand() {
        let after = Cli::try_parse_from(["lored", "doctor", "--config", "/tmp/a.toml"]).unwrap();
        match after.command {
            Some(Command::Doctor(args)) => {
                assert_eq!(args.config, Some(PathBuf::from("/tmp/a.toml")))
            }
            other => panic!("expected Doctor, got {other:?}"),
        }

        let before = Cli::try_parse_from(["lored", "--config", "/tmp/b.toml", "doctor"]).unwrap();
        assert_eq!(before.config, Some(PathBuf::from("/tmp/b.toml")));
        assert!(matches!(before.command, Some(Command::Doctor(_))));
    }

    #[test]
    fn run_rejects_serve_only_flags_on_other_subcommands() {
        let bad_cfg = Cli::try_parse_from(["lored", "--config", "/tmp/x.toml", "digest"]).unwrap();
        let err = run(bad_cfg).unwrap_err().to_string();
        assert!(
            err.contains("--config only applies to 'serve' and 'doctor'"),
            "{err}"
        );

        let bad_hosts = Cli::try_parse_from([
            "lored",
            "--allowed-origin-hosts",
            "a.example",
            "key",
            "list",
        ])
        .unwrap();
        let err = run(bad_hosts).unwrap_err().to_string();
        assert!(
            err.contains("--allowed-origin-hosts only applies to 'serve'"),
            "{err}"
        );
    }
}
